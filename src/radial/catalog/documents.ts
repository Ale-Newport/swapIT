import { degrees, PDFDocument, rgb, StandardFonts } from 'pdf-lib';
import { appPaths, ensureDir } from '@/core/bridge';
import { readBytes, saveBytes } from '@/core/save';
import type { BatchResult, FileInfo, FileResult } from '@/core/types';
import { placeLabel } from '@/tools/pdf/page-numbers/logic';
import type { ActionCtx, ActionResult, RadialItem } from '../model';
import { ocrLanguages } from '../system';
import { dirOf, isKind, missing, pluralize, stemOf, task, ui, type CatalogInput } from './util';

/**
 * What iLovePDF, iLoveIMG and the "merge Word online" sites do, done on this Mac: rotate, number,
 * split, OCR, archive, repair and unlock PDFs; merge Word documents or anything into one PDF;
 * cut the subject out of a photo. Nothing is uploaded anywhere.
 */

const done = (results: FileResult[], started: number, failures: BatchResult['failures'] = []): BatchResult => ({
  results,
  failures,
  cancelled: false,
  elapsedMs: Date.now() - started,
});

async function loadPdf(file: FileInfo): Promise<PDFDocument> {
  try {
    // `updateMetadata: false` keeps the document's own producer and dates.
    return await PDFDocument.load(await readBytes(file.path), { updateMetadata: false });
  } catch {
    throw new Error(`“${file.name}” could not be opened — it may be password protected or damaged.`);
  }
}

/** Run `edit` on every PDF and save each beside the original with `suffix`. */
async function eachPdf(ctx: ActionCtx, suffix: string, edit: (doc: PDFDocument) => Promise<void> | void): Promise<BatchResult> {
  const started = Date.now();
  const results: FileResult[] = [];
  const failures: BatchResult['failures'] = [];
  for (const file of ctx.files) {
    try {
      const doc = await loadPdf(file);
      await edit(doc);
      results.push(await saveBytes(await doc.save(), { source: file.path, output: ctx.output({ suffix }), ext: 'pdf' }));
    } catch (err) {
      failures.push({ path: file.path, name: file.name, message: err instanceof Error ? err.message : String(err), details: null });
    }
  }
  if (results.length === 0 && failures.length > 0) throw new Error(failures[0].message);
  return done(results, started, failures);
}

// ------------------------------------------------------------------ PDF pages

function rotateItem(id: string, label: string, title: string, angle: 90 | 180 | 270, icon: string): RadialItem {
  return task({
    id,
    label,
    title,
    hint: 'Every page, without re-encoding anything',
    icon,
    keywords: ['rotate', 'turn', 'orientation', 'girar', 'rotar', 'pdf'],
    run: (ctx) =>
      eachPdf(ctx, '-rotated', (doc) => {
        for (const page of doc.getPages()) page.setRotation(degrees((page.getRotation().angle + angle) % 360));
      }),
  });
}

/** "1 / 12" at the bottom centre of every page, upright whatever the page's rotation. */
async function numberPages(doc: PDFDocument): Promise<void> {
  const font = await doc.embedFont(StandardFonts.Helvetica);
  const pages = doc.getPages();
  const size = 10;
  pages.forEach((page, i) => {
    const text = `${i + 1} / ${pages.length}`;
    const { width, height } = page.getSize();
    const at = placeLabel({
      pageWidth: width,
      pageHeight: height,
      rotation: page.getRotation().angle,
      anchor: 'bottom-center',
      margin: 24,
      textWidth: font.widthOfTextAtSize(text, size),
      fontSize: size,
    });
    page.drawText(text, { x: at.x, y: at.y, size, font, color: rgb(0.25, 0.25, 0.25), rotate: degrees(at.rotate) });
  });
}

/** Every page as its own PDF, in a folder named after the document. */
async function splitIntoPages(ctx: ActionCtx): Promise<BatchResult> {
  const started = Date.now();
  const results: FileResult[] = [];
  for (const file of ctx.files) {
    const doc = await loadPdf(file);
    const count = doc.getPageCount();
    if (count < 2) throw new Error(`“${file.name}” has a single page — there is nothing to split.`);
    const folder = await ensureDir(`${dirOf(file.path)}/${stemOf(file.name)} pages`);
    const width = String(count).length;
    for (let i = 0; i < count; i += 1) {
      const single = await PDFDocument.create();
      const [page] = await single.copyPages(doc, [i]);
      single.addPage(page);
      results.push(
        await saveBytes(await single.save(), {
          source: file.path,
          output: { mode: 'custom', dir: folder, suffix: null, collision: 'rename', filename: `${stemOf(file.name)} p${String(i + 1).padStart(width, '0')}` },
          ext: 'pdf',
        }),
      );
    }
  }
  return done(results, started);
}

/** Remove the owner password (printing/copying restrictions). A file that needs a password to open goes to the tool that asks for it. */
async function unlock(ctx: ActionCtx): Promise<BatchResult | ActionResult | void> {
  const batch = await ctx.job({
    command: 'decrypt_pdf',
    label: `Unlock ${pluralize(ctx.files.length, 'PDF')}`,
    total: ctx.files.length,
    args: { inputs: ctx.paths, password: '', output: ctx.output({ suffix: '-unlocked' }) },
  });
  const needsPassword = batch.failures.filter((f) => /password/i.test(f.message));
  if (needsPassword.length > 0 && batch.results.length === 0) {
    await ctx.openMain('/t/pdf/decrypt', needsPassword.map((f) => f.path));
    return;
  }
  return batch;
}

export function pdfPageItems(input: CatalogInput): RadialItem[] {
  if (!isKind(input.files, 'pdf')) return [];
  const { bins } = input;
  const many = input.files.length > 1;
  return [
    rotateItem('pdf:rotate-cw', 'Rotate right', 'Rotate pages 90° clockwise', 90, 'RotateCw'),
    rotateItem('pdf:rotate-ccw', 'Rotate left', 'Rotate pages 90° counter-clockwise', 270, 'RotateCcw'),
    rotateItem('pdf:rotate-180', 'Upside down', 'Turn pages upside down', 180, 'RefreshCw'),
    task({
      id: 'pdf:numbers',
      label: 'Page numbers',
      title: 'Add page numbers',
      hint: '“1 / 12” at the bottom of every page',
      icon: 'ListOrdered',
      keywords: ['page numbers', 'number', 'paginate', 'numerar', 'números de página', 'paginar'],
      run: (ctx) => eachPdf(ctx, '-numbered', numberPages),
    }),
    task({
      id: 'pdf:split-pages',
      label: 'Every page',
      title: many ? 'Split every PDF into single pages' : 'Split into single pages',
      hint: 'One PDF per page, in a folder beside it',
      icon: 'Files',
      keywords: ['split', 'pages', 'separate', 'burst', 'dividir', 'separar', 'páginas'],
      run: splitIntoPages,
    }),
    task({
      id: 'pdf:ocr',
      label: 'OCR',
      title: 'Make searchable (OCR)',
      hint: 'Scanned pages become text you can search and copy',
      icon: 'ScanText',
      needs: ['tesseract', 'pdftoppm'],
      unavailable: missing(bins, 'tesseract', 'pdftoppm'),
      keywords: ['ocr', 'searchable', 'scan', 'recognize', 'text layer', 'escaneado', 'reconocer', 'buscable'],
      run: async (ctx) =>
        ctx.job({
          command: 'pdf_ocr',
          label: `Recognise text in ${pluralize(ctx.files.length, 'PDF')}`,
          total: ctx.files.length,
          args: { inputs: ctx.paths, languages: await ocrLanguages(), output: ctx.output({ suffix: '-searchable' }) },
        }),
    }),
    task({
      id: 'pdf:pdfa',
      label: 'PDF/A',
      glyph: 'PDF/A',
      title: 'Convert to PDF/A',
      hint: 'The archival format — fonts embedded, colours fixed',
      icon: 'Archive',
      needs: ['gs'],
      unavailable: missing(bins, 'gs'),
      keywords: ['pdfa', 'pdf/a', 'archive', 'archival', 'iso 19005', 'archivar', 'conservación'],
      run: (ctx) =>
        ctx.job({
          command: 'pdf_to_pdfa',
          label: `PDF/A · ${pluralize(ctx.files.length, 'PDF')}`,
          total: ctx.files.length,
          args: { inputs: ctx.paths, output: ctx.output({ suffix: '-PDFA' }) },
        }),
    }),
    task({
      id: 'pdf:repair',
      label: 'Repair',
      title: 'Repair a damaged PDF',
      hint: 'Rebuilds what will not open',
      icon: 'Wrench',
      needs: ['qpdf'],
      unavailable: bins.qpdf === false && bins.gs === false ? missing(bins, 'qpdf') : undefined,
      keywords: ['repair', 'fix', 'broken', 'damaged', 'corrupt', 'reparar', 'dañado', 'arreglar'],
      run: (ctx) =>
        ctx.job({
          command: 'repair_pdf',
          label: `Repair ${pluralize(ctx.files.length, 'PDF')}`,
          total: ctx.files.length,
          args: { inputs: ctx.paths, output: ctx.output({ suffix: '-repaired' }) },
        }),
    }),
    task({
      id: 'pdf:unlock',
      label: 'Unlock',
      title: 'Remove restrictions',
      hint: 'Printing and copying allowed again',
      icon: 'LockOpen',
      needs: ['qpdf'],
      unavailable: missing(bins, 'qpdf'),
      keywords: ['unlock', 'decrypt', 'remove password', 'restrictions', 'desbloquear', 'quitar contraseña'],
      run: unlock,
    }),
    ui({
      id: 'pdf:watermark',
      label: 'Watermark…',
      title: 'Add a watermark',
      hint: 'Opens the watermark tool',
      icon: 'Stamp',
      keywords: ['watermark', 'stamp', 'confidential', 'marca de agua', 'sello'],
      run: (ctx) => ctx.openMain('/t/pdf/watermark', ctx.paths),
    }),
    ui({
      id: 'pdf:organize',
      label: 'Organize…',
      title: 'Reorder or delete pages',
      hint: 'Opens the page organiser',
      icon: 'LayoutGrid',
      keywords: ['organize', 'reorder', 'delete pages', 'sort pages', 'organizar', 'ordenar', 'eliminar páginas'],
      run: (ctx) => ctx.openMain('/t/pdf/reorder', ctx.paths),
    }),
  ];
}

// ------------------------------------------------------------------ documents

/** Word-processor files: the ones that can become one Word document. */
const WORD_LIKE = new Set(['docx', 'doc', 'odt', 'rtf', 'pages', 'wpd', 'dotx', 'docm', 'txt', 'md', 'html', 'htm']);
const NEEDS_OFFICE = new Set(['doc', 'pages', 'wpd', 'dotx', 'docm']);

function isWordLike(file: FileInfo): boolean {
  return WORD_LIKE.has(file.extension.toLowerCase());
}

/** Office documents first become PDFs (LibreOffice), then everything is merged with pdf-lib. */
async function combineIntoPdf(ctx: ActionCtx): Promise<BatchResult> {
  const started = Date.now();
  const temp = (await appPaths()).temp;
  const out = await PDFDocument.create();
  for (const [i, file] of ctx.files.entries()) {
    ctx.status(`${i + 1} of ${ctx.files.length} · ${file.name}`);
    let path = file.path;
    if (file.kind !== 'pdf') {
      const converted = await ctx.job({
        command: 'convert_document',
        label: `Preparing ${file.name}`,
        args: {
          inputs: [file.path],
          targetFormat: 'pdf',
          output: { mode: 'custom', dir: temp, suffix: `-merge-${Date.now().toString(36)}`, collision: 'rename', filename: null },
        },
      });
      const made = converted.results[0];
      if (!made) throw new Error(converted.failures[0]?.message ?? `“${file.name}” could not be turned into a PDF.`);
      path = made.path;
    }
    let src: PDFDocument;
    try {
      src = await PDFDocument.load(await readBytes(path));
    } catch {
      throw new Error(`“${file.name}” could not be opened — it may be password protected or damaged.`);
    }
    const pages = await out.copyPages(src, src.getPageIndices());
    pages.forEach((p) => out.addPage(p));
  }
  const first = ctx.files[0];
  const saved = await saveBytes(await out.save(), {
    source: first.path,
    output: ctx.output({ filename: `${stemOf(first.name)} + ${ctx.files.length - 1} more` }),
    ext: 'pdf',
  });
  return done([saved], started);
}

export function documentMergeItems(input: CatalogInput): RadialItem[] {
  const { files, bins } = input;
  if (files.length < 2 || files.some((f) => f.isDir)) return [];
  const items: RadialItem[] = [];
  const officeDocs = files.filter((f) => f.kind === 'document');
  const allWord = files.every(isWordLike) && files.some((f) => f.kind === 'document');
  if (allWord) {
    const needsOffice = files.some((f) => NEEDS_OFFICE.has(f.extension.toLowerCase()));
    items.push(
      task({
        id: 'doc:merge',
        label: 'Merge',
        glyph: 'DOCX',
        title: `Merge ${files.length} documents into one Word file`,
        hint: 'In the order selected, each on a new page',
        icon: 'Combine',
        needs: needsOffice ? ['pandoc', 'soffice'] : ['pandoc'],
        unavailable: missing(bins, 'pandoc', ...(needsOffice ? (['soffice'] as const) : [])),
        keywords: ['merge', 'join', 'combine word', 'unir word', 'combinar', 'juntar documentos', 'docx'],
        run: (ctx) =>
          ctx.job({
            command: 'merge_documents',
            label: `Merge ${pluralize(ctx.files.length, 'document')}`,
            total: ctx.files.length,
            args: { inputs: ctx.paths, output: ctx.output({ filename: `${stemOf(ctx.files[0].name)} + ${ctx.files.length - 1} more` }) },
          }),
      }),
    );
  }
  const pdfable = files.every((f) => f.kind === 'pdf' || f.kind === 'document');
  if (pdfable && officeDocs.length > 0) {
    items.push(
      task({
        id: 'doc:merge-pdf',
        label: 'One PDF',
        glyph: 'PDF',
        title: `Combine ${files.length} files into one PDF`,
        hint: 'Documents are turned into PDF first, in the order selected',
        icon: 'Combine',
        needs: ['soffice'],
        unavailable: missing(bins, 'soffice'),
        keywords: ['merge pdf', 'combine', 'one pdf', 'unir pdf', 'combinar', 'juntar'],
        run: combineIntoPdf,
      }),
    );
  }
  return items;
}

// ------------------------------------------------------------------ images

export function imageExtraItems(input: CatalogInput): RadialItem[] {
  if (!isKind(input.files, 'image')) return [];
  return [
    task({
      id: 'image:cutout',
      label: 'No background',
      title: 'Remove the background',
      hint: 'Keeps the subject, as a transparent PNG',
      icon: 'Eraser',
      keywords: ['remove background', 'background', 'cutout', 'transparent', 'quitar fondo', 'eliminar fondo', 'recortar sujeto'],
      run: (ctx) =>
        ctx.job({
          command: 'remove_background',
          label: `Remove background · ${pluralize(ctx.files.length, 'image')}`,
          total: ctx.files.length,
          args: { inputs: ctx.paths, output: ctx.output({ suffix: '-cutout' }) },
        }),
    }),
    ui({
      id: 'image:crop',
      label: 'Crop…',
      title: 'Crop',
      hint: 'Opens the crop tool',
      icon: 'Crop',
      keywords: ['crop', 'cut', 'trim', 'recortar'],
      run: (ctx) => ctx.openMain('/t/images/crop', ctx.paths),
    }),
    ui({
      id: 'image:watermark',
      label: 'Watermark…',
      title: 'Add a watermark',
      hint: 'Opens the watermark tool',
      icon: 'Stamp',
      keywords: ['watermark', 'logo', 'stamp', 'marca de agua'],
      run: (ctx) => ctx.openMain('/t/images/watermark', ctx.paths),
    }),
  ];
}
