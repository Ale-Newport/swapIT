import { toolsForFiles, visibleTools } from '@/core/registry';
import type { AwakeStatus } from '@/core/awake';
import type { ClipboardSummary } from '@/core/quick';
import type { FileInfo } from '@/core/types';
import type { RadialItem } from '../model';
import { applyLayout, layoutKeyFor, leaves, sanitizeLayouts } from '../layouts';
import { flattenItems } from '../menu';
import { awakeParts } from './awake';
import { clipboardItems, createItems, newFileItems } from './create';
import { convertItems } from './convert';
import { documentMergeItems, imageExtraItems, pdfPageItems } from './documents';
import { editItems } from './edit';
import { extraItems } from './extras';
import { mergeItems, splitItems } from './merge';
import { textItems } from './text';
import { toolItems } from './tools';
import { compact, menu, preferAvailable, shortLabel, ui, type CatalogInput } from './util';

/**
 * The ring's design rules, in one place:
 *
 *  1. Six petals at most, ever. More than that is a list, and a list is what the
 *     right-click menu already is.
 *  2. The first ring is what you most likely want for *this* selection. Nothing else.
 *  3. Everything else is one petal away ("More") — never a page, never a scroll.
 *  4. Anything Finder already does well from the right-click menu (open, Quick Look,
 *     move, duplicate, compress, rename, new folder, Trash) is not on the ring.
 *  5. Typing finds anything, including what no ring shows.
 */

export interface BuildArgs extends CatalogInput {
  intent: string;
  clipboard: ClipboardSummary | null;
  /** Whether the Mac is being kept awake right now; unknown (null) reads as "not". */
  awake?: AwakeStatus | null;
  /** The user's own rings (`radialLayouts` in the settings), as stored. */
  layouts?: unknown;
}

export interface MenuModel {
  /** The first ring: the user's own if they made one for this kind of file, else the standard one. */
  root: RadialItem[];
  /** The standard first ring, whatever the user has changed. */
  standard: RadialItem[];
  /** Every action this kind of file can offer, for the editor that arranges them. */
  candidates: RadialItem[];
  /** Everything typing can reach: the rings plus actions no ring shows. */
  pool: RadialItem[];
}

const byId = (items: RadialItem[]) => new Map(items.map((i) => [i.id, i]));

/** Tools of the full app that suit these files, as search-only "open in Toolbox" entries. */
function toolboxEntries(files: FileInfo[]): RadialItem[] {
  const suited = files.length > 0 ? toolsForFiles(files) : [];
  const rest = visibleTools().filter((t) => !suited.includes(t));
  return [...suited, ...rest].map((tool) =>
    ui({
      id: `toolbox:${tool.id}`,
      label: shortLabel(tool.name),
      title: tool.quickLabel ?? tool.name,
      hint: tool.description,
      icon: tool.icon,
      keywords: [...(tool.keywords ?? []), tool.category],
      run: (ctx) => ctx.openMain(`/t/${tool.id}`, tool.standalone ? undefined : ctx.paths),
    }),
  );
}

/** The format petals people reach for, in order, skipping the format the file already is. */
function direct(map: Map<string, RadialItem>, exts: string[], count: number): RadialItem[] {
  return preferAvailable(
    compact(exts.map((e) => map.get(`convert:${e}`))),
    count,
  );
}

// ------------------------------------------------------------------ per kind

function imageRoot(input: CatalogInput, all: Map<string, RadialItem>, convert: RadialItem[]): RadialItem[] {
  const many = input.files.length > 1;
  // Several images: one PDF, one tall or wide picture, or a grid, all one petal away.
  const combine = many
    ? menu({
        id: 'menu:combine',
        label: 'Combine',
        title: 'One PDF, one image or a grid',
        icon: 'Combine',
        keywords: ['merge', 'combine', 'join', 'collage', 'stitch', 'unir imágenes', 'juntar fotos', 'one pdf'],
        children: ['convert:pdf', 'image:stitch-v', 'image:stitch-h', 'image:contact'].map((id) => all.get(id)),
      })
    : null;
  const formats = direct(all, many ? ['jpg', 'png', 'webp'] : ['jpg', 'png', 'webp', 'pdf'], many ? 2 : 3);
  const shown = new Set(formats.map((i) => i.id));
  const otherFormats = menu({
    id: 'menu:formats',
    label: 'Other formats',
    title: 'More formats',
    icon: 'Repeat',
    keywords: ['format', 'convert', 'avif', 'tiff', 'bmp', 'gif', 'ico'],
    children: convert.filter((i) => !shown.has(i.id)).slice(0, 6),
  });
  const resize = menu({
    id: 'menu:resize',
    label: 'Resize',
    title: 'Smaller or bigger',
    hint: 'Half, a quarter, a width in pixels, or 2×',
    icon: 'Scaling',
    keywords: ['resize', 'scale', 'smaller', 'bigger', 'redimensionar'],
    children: ['edit:resize-50', 'edit:resize-25', 'edit:resize-1920', 'edit:resize-1280', 'edit:upscale'].map((id) => all.get(id)),
  });
  const edit = menu({
    id: 'menu:edit',
    label: 'Edit',
    title: 'Rotate, mirror, black & white…',
    icon: 'Wand2',
    keywords: ['edit', 'rotate', 'flip', 'mirror', 'exif', 'metadata', 'grayscale', 'crop', 'watermark'],
    children: ['edit:rotate-cw', 'edit:rotate-ccw', 'edit:flip', 'edit:grayscale', 'image:crop', 'image:watermark'].map((id) => all.get(id)),
  });
  const read = menu({
    id: 'menu:read',
    label: 'Read',
    title: 'Text, QR codes and colours in it',
    icon: 'ScanText',
    keywords: ['ocr', 'qr', 'palette', 'colors'],
    children: ['tool:ocr', 'tool:qr-scan', 'tool:palette'].map((id) => all.get(id)),
  });
  const extras = menu({
    id: 'menu:extras',
    label: 'Extras',
    title: 'Metadata, data URL, wallpaper, checksum',
    icon: 'Sparkles',
    children: ['edit:strip', ...(input.files.length === 1 ? ['tool:base64', 'tool:wallpaper', 'tool:hash'] : [])].map((id) => all.get(id)),
  });
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'More things to do with this image',
    icon: 'Ellipsis',
    children: [all.get('image:cutout'), otherFormats, edit, read, extras],
  });
  return compact([...formats, combine, all.get('edit:compress'), resize, more]);
}

function videoRoot(all: Map<string, RadialItem>, convert: RadialItem[]): RadialItem[] {
  const join = all.get('media:join');
  const formats = direct(all, ['mp4', 'gif', 'mp3', 'webm'], join ? 2 : 3);
  const shown = new Set(formats.map((i) => i.id));
  const otherFormats = menu({
    id: 'menu:formats',
    label: 'Other formats',
    title: 'More formats',
    icon: 'Repeat',
    children: convert.filter((i) => !shown.has(i.id)).slice(0, 6),
  });
  const edit = menu({
    id: 'menu:edit',
    label: 'Edit',
    title: 'Size, speed, direction',
    icon: 'Wand2',
    keywords: ['edit', 'speed', 'reverse', 'rotate', '720', '1080'],
    children: ['edit:video-720', 'edit:video-1080', 'edit:video-2x', 'edit:video-half', 'edit:video-reverse', 'edit:video-rotate'].map((id) => all.get(id)),
  });
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'More things to do with this video',
    icon: 'Ellipsis',
    children: [otherFormats, edit, all.get('edit:video-trim'), all.get('edit:video-thumb'), all.get('tool:info')],
  });
  return compact([join, ...formats, all.get('edit:video-compress'), all.get('edit:mute'), more]);
}

function audioRoot(all: Map<string, RadialItem>, convert: RadialItem[]): RadialItem[] {
  const join = all.get('media:join');
  const formats = direct(all, ['mp3', 'm4a', 'wav', 'flac'], join ? 2 : 3);
  const shown = new Set(formats.map((i) => i.id));
  const otherFormats = menu({
    id: 'menu:formats',
    label: 'Other formats',
    title: 'More formats',
    icon: 'Repeat',
    children: convert.filter((i) => !shown.has(i.id)).slice(0, 6),
  });
  const edit = menu({
    id: 'menu:edit',
    label: 'Edit',
    title: 'Volume, speed, mono, voice',
    icon: 'Wand2',
    keywords: ['edit', 'volume', 'speed', 'mono', 'voice'],
    children: ['edit:audio-louder', 'edit:audio-quieter', 'edit:audio-fast', 'edit:audio-mono', 'edit:audio-voice'].map((id) => all.get(id)),
  });
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'More things to do with this audio',
    icon: 'Ellipsis',
    children: [otherFormats, edit, all.get('edit:audio-trim'), all.get('tool:info')],
  });
  return compact([join, ...formats, all.get('edit:normalize'), all.get('edit:audio-small'), more]);
}

/**
 * PDFs get what iLovePDF puts first — merge, split, compress, to Word, to JPG, OCR — with the
 * rest (rotate, page numbers, watermark, PowerPoint, PDF/A, protect, unlock, repair) one ring away.
 */
function pdfRoot(input: CatalogInput, all: Map<string, RadialItem>): RadialItem[] {
  const pick = (ids: string[]) => ids.map((id) => all.get(id));
  const many = input.files.length > 1;
  const split = menu({
    id: 'menu:split',
    label: 'Split',
    title: 'Split, extract or reorder pages',
    icon: 'Split',
    keywords: ['split', 'pages', 'extract', 'dividir'],
    children: pick(['pdf:split-pages', 'pdf:split', 'pdf:organize']),
  });
  const pages = menu({
    id: 'menu:pdf-edit',
    label: 'Edit',
    title: 'Rotate, number, watermark',
    icon: 'Wand2',
    keywords: ['edit', 'rotate', 'page numbers', 'watermark', 'editar'],
    children: pick(['pdf:rotate-cw', 'pdf:rotate-ccw', 'pdf:rotate-180', 'pdf:numbers', 'pdf:watermark']),
  });
  const formats = menu({
    id: 'menu:formats',
    label: 'Other formats',
    title: 'PowerPoint, PNG, text, PDF/A',
    icon: 'Repeat',
    keywords: ['convert', 'format', 'powerpoint', 'pptx', 'png', 'text', 'pdfa'],
    children: pick(['convert:pptx', 'convert:png', 'convert:txt', 'pdf:pdfa']),
  });
  const security = menu({
    id: 'menu:security',
    label: 'Protect',
    title: 'Add or remove protection',
    icon: 'Lock',
    keywords: ['password', 'protect', 'unlock', 'encrypt', 'decrypt', 'proteger', 'desbloquear'],
    children: pick(['pdf:protect', 'pdf:unlock']),
  });
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'More things to do with this PDF',
    icon: 'Ellipsis',
    children: [many ? split : null, pages, formats, security, all.get('pdf:compress-max'), all.get('pdf:repair')],
  });
  return compact([
    many ? all.get('pdf:merge') : split,
    all.get('pdf:compress'),
    all.get('convert:docx'),
    all.get('convert:jpg'),
    all.get('pdf:ocr'),
    more,
  ]);
}

function documentRoot(convert: RadialItem[], merges: RadialItem[], splits: RadialItem[]): RadialItem[] {
  const order = ['pdf', 'docx', 'xlsx', 'pptx', 'csv', 'txt', 'md', 'html'];
  const sorted = [...convert].sort((a, b) => rank(order, a) - rank(order, b));
  // Several documents: merging them is what people came for. One deck or workbook: splitting it.
  const actions = [...merges, ...splits].slice(0, 4);
  const lead = [...actions, ...preferAvailable(sorted, 5 - actions.length)];
  const shown = new Set(lead.map((i) => i.id));
  const more = menu({
    id: 'menu:formats',
    label: 'Other formats',
    title: 'More formats',
    icon: 'Repeat',
    children: sorted.filter((i) => !shown.has(i.id)).slice(0, 6),
  });
  return compact([...lead, more]);
}

function rank(order: string[], item: RadialItem): number {
  const ext = item.id.replace(/^convert:/, '');
  const i = order.indexOf(ext);
  return i === -1 ? order.length : i;
}

function textRoot(files: FileInfo[], text: RadialItem[], merges: RadialItem[]): RadialItem[] {
  if (files.length === 0) return [];
  const quick = text.filter((i) => i.id === 'text:stats' || i.id === 'text:copy');
  const conversions = text.filter((i) => !quick.includes(i));
  // Several files: joining them (or stacking their rows) comes first.
  const room = 5 - merges.length;
  const lead = [...merges, ...conversions.slice(0, room)];
  const overflow = [...conversions.slice(room), ...quick];
  if (lead.length + overflow.length <= 6) return [...lead, ...overflow];
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'Count words, copy the text…',
    icon: 'Ellipsis',
    children: overflow.slice(0, 6),
  });
  return compact([...lead, more]);
}

/** Pick the right first ring for what is selected. */
function filesRoot(
  input: CatalogInput,
  parts: { all: Map<string, RadialItem>; convert: RadialItem[]; text: RadialItem[]; tools: RadialItem[]; merges: RadialItem[]; splits: RadialItem[] },
): RadialItem[] {
  const { files } = input;
  const { all, convert, text, tools, merges, splits } = parts;
  const kinds = new Set(files.map((f) => f.kind));
  const only = kinds.size === 1 ? [...kinds][0] : null;

  switch (only) {
    case 'image':
      return imageRoot(input, all, convert);
    case 'svg':
      return preferAvailable(convert, 3);
    case 'video':
      return videoRoot(all, convert);
    case 'audio':
      return audioRoot(all, convert);
    case 'pdf':
      return pdfRoot(input, all);
    case 'document':
      return documentRoot(convert, merges, splits);
    case 'archive':
      return tools.slice(0, 6);
    case 'folder':
      return tools.slice(0, 6);
    case 'text':
    case 'data':
    case 'code':
      return textRoot(files, text, merges);
    default:
      // A mix, or something with no converter of its own: the common conversions, then the
      // checksum. PDFs and documents together can become one PDF.
      return compact([...merges, ...preferAvailable(convert, 4 - merges.length), all.get('tool:hash')]);
  }
}

// ------------------------------------------------------------------ create

function createRoot(input: CatalogInput, clipboard: ClipboardSummary | null, awakeMenu: RadialItem | null): RadialItem[] {
  const create = new Map(createItems(input, clipboard).map((i) => [i.id, i]));
  const types = new Map(newFileItems().map((i) => [i.id, i]));
  const clip = clipboardItems();

  const web = menu({
    id: 'menu:new-web',
    label: 'Web',
    title: 'HTML, CSS, JavaScript, TypeScript',
    icon: 'Globe',
    children: ['new:html', 'new:css', 'new:js', 'new:ts'].map((id) => types.get(id)),
  });
  const data = menu({
    id: 'menu:new-data',
    label: 'Data',
    title: 'JSON, CSV, YAML, XML, SVG',
    icon: 'Braces',
    children: ['new:json', 'new:csv', 'new:yaml', 'new:xml', 'new:svg'].map((id) => types.get(id)),
  });
  const scripts = menu({
    id: 'menu:new-code',
    label: 'Scripts',
    title: 'Python, Shell, Swift',
    icon: 'Terminal',
    children: ['new:py', 'new:sh', 'new:swift'].map((id) => types.get(id)),
  });
  const newFile = menu({
    id: 'menu:new-file',
    label: 'Other file',
    title: 'A different kind of file',
    hint: 'Web, data or code',
    icon: 'FilePlus2',
    keywords: ['new file', 'create', 'html', 'json', 'python', 'nuevo archivo'],
    children: [web, data, scripts],
  });
  const clipboardMenu = menu({
    id: 'menu:clipboard',
    label: 'Clipboard',
    title: 'UUID, password, date, plain text',
    icon: 'Clipboard',
    children: clip.filter((i) => i.id !== 'clip:qr').slice(0, 6),
  });
  const more = menu({
    id: 'menu:more',
    label: 'More',
    title: 'More things to make',
    icon: 'Ellipsis',
    children: [create.get('create:daily'), create.get('create:ocr-screen'), awakeMenu, clip.find((i) => i.id === 'clip:qr'), clipboardMenu, create.get('create:app')],
  });
  return compact([create.get('create:text'), create.get('create:markdown'), create.get('create:record'), newFile, create.get('create:paste'), more]);
}

/**
 * Build the menu for this context. With files selected the ring is about *those files*;
 * with nothing selected it is about making something new.
 */
export function buildMenu(args: BuildArgs): MenuModel {
  const { files, clipboard } = args;
  const input: CatalogInput = { files, folder: args.folder, bins: args.bins, settings: args.settings };

  const create = createItems(input, clipboard);
  const types = newFileItems();
  const clip = clipboardItems();
  const tools = toolboxEntries(files);
  const awake = awakeParts(args.awake ?? null);

  const layout = sanitizeLayouts(args.layouts)[layoutKeyFor(files)];

  if (files.length === 0) {
    const standard = createRoot(input, clipboard, awake.menu);
    const candidates = leaves([...standard, ...create, ...types, ...clip, ...awake.leaves]);
    return {
      root: applyLayout(standard, candidates, layout),
      standard,
      candidates,
      // Switching an action off takes it off the ring, not out of reach: typing still finds it.
      pool: dedupe([...flattenItems(standard), ...create, ...types, ...clip, ...awake.leaves, ...tools]),
    };
  }

  const convert = convertItems(input);
  const text = textItems(input);
  const edit = editItems(input);
  const toolSet = toolItems(input);
  const pdfPages = pdfPageItems(input);
  // Slides and spreadsheets merge as such; anything office-like can also become one PDF.
  const merges = [...mergeItems(input), ...documentMergeItems(input)];
  const splits = splitItems(input);
  const imageExtras = imageExtraItems(input);
  const all = byId([...convert, ...text, ...edit, ...toolSet, ...pdfPages, ...imageExtras, ...merges, ...splits]);
  // Images and media place their merges themselves; the rest lead with them.
  const leading = merges.filter((i) => !i.id.startsWith('image:') && i.id !== 'media:join');
  const standard = filesRoot(input, { all, convert, text, tools: toolSet, merges: leading, splits });
  const candidates = leaves([...standard, ...convert, ...text, ...edit, ...pdfPages, ...merges, ...splits, ...imageExtras, ...toolSet]);
  const root = applyLayout(standard, candidates, layout);

  // Everything the rings do not show is still one search away.
  const pool = dedupe([
    ...flattenItems(standard),
    ...convert,
    ...text,
    ...edit,
    ...pdfPages,
    ...merges,
    ...splits,
    ...imageExtras,
    ...toolSet,
    ...extraItems(input),
    ...create,
    ...types,
    ...clip,
    ...awake.leaves,
    ...tools,
  ]);
  return { root, standard, candidates, pool };
}

function dedupe(items: RadialItem[]): RadialItem[] {
  return flattenItems(items);
}
