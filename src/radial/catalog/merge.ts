import type { FileInfo } from '@/core/types';
import type { ActionCtx, RadialItem } from '../model';
import { missing, pluralize, stemOf, task, type CatalogInput } from './util';

/**
 * Merging and splitting whatever the "merge online" sites merge: PowerPoint decks (each slide
 * keeps its design and notes), Excel workbooks and CSV tables, audio, video, images and text.
 * Word and PDF merges live in `documents.ts`; PDF ones in `edit.ts`.
 */

const SLIDES = new Set(['pptx', 'pptm', 'ppsx', 'ppsm', 'potx', 'potm', 'ppt', 'pps', 'pot', 'odp', 'otp', 'key']);
/** Decks merged directly; the others are opened with LibreOffice first. */
const SLIDES_DIRECT = new Set(['pptx', 'pptm', 'ppsx', 'ppsm', 'potx', 'potm']);
const WORKBOOKS = new Set(['xlsx', 'xlsm', 'xlsb', 'xls', 'ods', 'fods', 'numbers']);
/** Workbooks read without LibreOffice when only the values are needed. */
const WORKBOOKS_DIRECT = new Set(['xlsx', 'xlsm', 'xlsb', 'xls', 'ods']);
const TABLES = new Set(['csv', 'tsv', 'tab']);

/** Text files that join into one: same family, and a format where joining makes sense. */
const TEXT_FAMILY: Record<string, string> = {
  txt: 'text', text: 'text', log: 'log', md: 'markdown', markdown: 'markdown', rst: 'rst', tex: 'tex',
  json: 'json', jsonl: 'jsonl', ndjson: 'jsonl', yaml: 'yaml', yml: 'yaml', toml: 'toml', ini: 'ini',
  js: 'js', mjs: 'js', cjs: 'js', ts: 'ts', tsx: 'tsx', jsx: 'jsx', css: 'css', scss: 'scss', sql: 'sql',
  py: 'py', sh: 'sh', zsh: 'sh', rb: 'rb', php: 'php', swift: 'swift', go: 'go', rs: 'rs', java: 'java',
  kt: 'kt', c: 'c', h: 'c', cpp: 'cpp', hpp: 'cpp', cs: 'cs', vue: 'vue',
};

const ext = (f: FileInfo) => f.extension.toLowerCase();
const every = (files: FileInfo[], ...sets: Set<string>[]) => files.length > 0 && files.every((f) => sets.some((s) => s.has(ext(f))));

/** "Report + 3 more", the name a merge is saved under (beside the first file). */
function mergedName(ctx: ActionCtx): string {
  return `${stemOf(ctx.files[0].name)} + ${ctx.files.length - 1} more`;
}

function textFamily(files: FileInfo[]): string | null {
  const families = new Set(files.map((f) => TEXT_FAMILY[ext(f)] ?? null));
  if (families.size !== 1) return null;
  return [...families][0];
}

export function mergeItems(input: CatalogInput): RadialItem[] {
  const { files, bins } = input;
  if (files.length < 2 || files.some((f) => f.isDir)) return [];
  const n = files.length;
  const items: RadialItem[] = [];

  if (every(files, SLIDES)) {
    const office = files.some((f) => !SLIDES_DIRECT.has(ext(f)));
    items.push(
      task({
        id: 'slides:merge',
        label: 'Merge',
        glyph: 'PPTX',
        title: `Merge ${n} presentations`,
        hint: 'In the order selected; every slide keeps its design and notes',
        icon: 'Combine',
        needs: office ? ['soffice'] : [],
        unavailable: office ? missing(bins, 'soffice') : undefined,
        keywords: ['merge', 'join', 'combine', 'powerpoint', 'pptx', 'keynote', 'slides', 'unir powerpoint', 'unir presentaciones', 'combinar diapositivas', 'juntar'],
        run: (ctx) =>
          ctx.job({
            command: 'merge_presentations',
            label: `Merge ${pluralize(ctx.files.length, 'presentation')}`,
            total: ctx.files.length + 1,
            args: { inputs: ctx.paths, output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      }),
    );
  }

  if (every(files, WORKBOOKS, TABLES)) {
    const allCsv = every(files, TABLES);
    const office = files.some((f) => !WORKBOOKS_DIRECT.has(ext(f)) && !TABLES.has(ext(f)));
    items.push(
      task({
        id: 'sheets:merge',
        label: 'One workbook',
        glyph: 'XLSX',
        title: `Put ${n} files in one workbook`,
        hint: 'Every sheet, with its formatting and formulas',
        icon: 'Combine',
        needs: ['soffice'],
        unavailable: missing(bins, 'soffice'),
        keywords: ['merge', 'combine', 'excel', 'workbook', 'sheets', 'xlsx', 'unir excel', 'combinar libros', 'juntar hojas', 'unir hojas de cálculo'],
        run: (ctx) =>
          ctx.job({
            command: 'merge_spreadsheets',
            label: `Merge ${pluralize(ctx.files.length, 'workbook')}`,
            total: ctx.files.length + 1,
            args: { inputs: ctx.paths, mode: 'sheets', output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      }),
      task({
        id: 'sheets:stack',
        label: 'Stack rows',
        glyph: allCsv ? 'CSV' : 'XLSX',
        title: `Stack the rows of ${n} tables`,
        hint: 'One table; columns lined up by their names',
        icon: 'Rows3',
        needs: office ? ['soffice'] : [],
        unavailable: office ? missing(bins, 'soffice') : undefined,
        keywords: ['append', 'stack', 'rows', 'combine csv', 'merge csv', 'union', 'unir csv', 'apilar filas', 'juntar filas', 'unir tablas'],
        run: (ctx) =>
          ctx.job({
            command: 'merge_spreadsheets',
            label: `Stack ${pluralize(ctx.files.length, 'table')}`,
            total: ctx.files.length + 1,
            args: { inputs: ctx.paths, mode: 'rows', output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      }),
    );
  }

  const media = files.every((f) => f.kind === 'audio') ? 'audio' : files.every((f) => f.kind === 'video') ? 'video' : null;
  if (media) {
    items.push(
      task({
        id: 'media:join',
        label: 'Merge',
        title: media === 'audio' ? `Join ${n} audio files` : `Join ${n} videos`,
        hint: media === 'audio' ? 'One track, in the order selected' : 'One video, in the order selected',
        icon: 'Combine',
        needs: ['ffmpeg', 'ffprobe'],
        unavailable: missing(bins, 'ffmpeg', 'ffprobe'),
        keywords:
          media === 'audio'
            ? ['merge audio', 'join mp3', 'concatenate', 'one track', 'unir audio', 'juntar canciones', 'unir mp3']
            : ['merge video', 'join videos', 'concatenate', 'unir videos', 'juntar vídeos', 'unir clips'],
        run: (ctx) =>
          ctx.job({
            command: 'join_media',
            label: `Join ${pluralize(ctx.files.length, media === 'audio' ? 'audio file' : 'video')}`,
            args: { inputs: ctx.paths, output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      }),
    );
  }

  if (files.every((f) => f.kind === 'image')) {
    const stitch = (id: string, label: string, title: string, direction: 'vertical' | 'horizontal', icon: string): RadialItem =>
      task({
        id,
        label,
        title,
        hint: direction === 'vertical' ? 'One under the other, at the first one’s width' : 'Next to each other, at the first one’s height',
        icon,
        keywords: ['merge images', 'combine images', 'stitch', 'collage', 'unir imágenes', 'juntar fotos', direction === 'vertical' ? 'vertical' : 'horizontal'],
        run: (ctx) =>
          ctx.job({
            command: 'stitch_images',
            label: `Stitch ${pluralize(ctx.files.length, 'image')}`,
            total: ctx.files.length + 1,
            args: { inputs: ctx.paths, direction, output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      });
    items.push(
      stitch('image:stitch-v', 'Top to bottom', 'One tall image', 'vertical', 'Rows3'),
      stitch('image:stitch-h', 'Side by side', 'One wide image', 'horizontal', 'Columns3'),
      task({
        id: 'image:contact',
        label: 'Grid',
        title: 'All in one grid',
        hint: 'A contact sheet of every image',
        icon: 'LayoutGrid',
        keywords: ['contact sheet', 'grid', 'collage', 'mosaic', 'cuadrícula', 'mosaico', 'hoja de contactos'],
        run: (ctx) =>
          ctx.job({
            command: 'contact_sheet',
            label: `Grid of ${pluralize(ctx.files.length, 'image')}`,
            total: ctx.files.length,
            args: {
              inputs: ctx.paths,
              opts: { columns: Math.min(6, Math.ceil(Math.sqrt(ctx.files.length))), thumbSize: 480, gap: 12, labels: false },
              output: ctx.output({ filename: mergedName(ctx) }),
            },
          }),
      }),
    );
  }

  const family = textFamily(files);
  if (family) {
    const what = family === 'json' ? 'One JSON array' : family === 'yaml' ? 'One YAML file, a document per file' : 'One file, in the order selected';
    items.push(
      task({
        id: 'text:join',
        label: 'Merge',
        glyph: ext(files[0]).toUpperCase().slice(0, 4),
        title: `Join ${n} files into one`,
        hint: what,
        icon: 'Combine',
        keywords: ['merge', 'join', 'concatenate', 'combine', 'cat', 'unir archivos', 'juntar texto', 'concatenar'],
        run: (ctx) =>
          ctx.job({
            command: 'join_text',
            label: `Join ${pluralize(ctx.files.length, 'file')}`,
            args: { inputs: ctx.paths, output: ctx.output({ filename: mergedName(ctx) }) },
          }),
      }),
    );
  }
  return items;
}

export function splitItems(input: CatalogInput): RadialItem[] {
  const { files, bins } = input;
  if (files.length === 0 || files.some((f) => f.isDir)) return [];
  const many = files.length > 1;
  const items: RadialItem[] = [];
  if (every(files, SLIDES)) {
    const office = files.some((f) => !SLIDES_DIRECT.has(ext(f)));
    items.push(
      task({
        id: 'slides:split',
        label: 'Every slide',
        title: many ? 'Split every presentation into slides' : 'Split into single slides',
        hint: 'One presentation per slide, in a folder beside it',
        icon: 'Files',
        needs: office ? ['soffice'] : [],
        unavailable: office ? missing(bins, 'soffice') : undefined,
        keywords: ['split', 'slides', 'separate', 'extract slide', 'dividir', 'separar diapositivas', 'dividir powerpoint'],
        run: (ctx) =>
          ctx.job({
            command: 'split_presentation',
            label: `Split ${pluralize(ctx.files.length, 'presentation')}`,
            total: ctx.files.length,
            args: { inputs: ctx.paths, output: ctx.output() },
          }),
      }),
    );
  }
  if (every(files, WORKBOOKS)) {
    items.push(
      task({
        id: 'sheets:split',
        label: 'Every sheet',
        title: many ? 'Split every workbook into sheets' : 'One file per sheet',
        hint: 'Each sheet as a workbook of its own, in a folder beside it',
        icon: 'Files',
        needs: ['soffice'],
        unavailable: missing(bins, 'soffice'),
        keywords: ['split', 'sheets', 'tabs', 'separate', 'dividir excel', 'separar hojas', 'una hoja por archivo'],
        run: (ctx) =>
          ctx.job({
            command: 'split_spreadsheet',
            label: `Split ${pluralize(ctx.files.length, 'workbook')}`,
            total: ctx.files.length,
            args: { inputs: ctx.paths, output: ctx.output() },
          }),
      }),
    );
  }
  return items;
}
