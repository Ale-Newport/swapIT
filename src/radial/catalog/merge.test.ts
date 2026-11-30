import { describe, expect, it } from 'vitest';
import type { AppSettings, OutputSpec } from '@/core/bridge';
import type { FileInfo, FileKind } from '@/core/types';
import type { ActionCtx, JobPlan } from '../model';
import { mergeItems, splitItems } from './merge';
import type { Bins } from './util';

const ALL: Bins = { ffmpeg: true, ffprobe: true, soffice: true };
const SETTINGS = { jpegQuality: 85, defaultVideoCrf: 23 };

function file(name: string, kind: FileKind): FileInfo {
  const dot = name.lastIndexOf('.');
  return { path: `/Users/demo/${name}`, name, stem: name.slice(0, dot), extension: name.slice(dot + 1), mime: '', kind, size: 1, isDir: false };
}

/** Run the item with `id` for `files` and return the command it asked for. */
async function planOf(id: string, files: FileInfo[], items = [...mergeItems({ files, folder: null, bins: ALL, settings: SETTINGS }), ...splitItems({ files, folder: null, bins: ALL, settings: SETTINGS })]): Promise<JobPlan> {
  const item = items.find((i) => i.id === id);
  if (!item?.run) throw new Error(`no ${id}`);
  let plan: JobPlan | undefined;
  const ctx = {
    files,
    paths: files.map((f) => f.path),
    folder: null,
    bins: ALL,
    settings: SETTINGS as unknown as AppSettings,
    output: (o?: Partial<OutputSpec>) => ({ mode: 'same_dir', collision: 'rename', ...o }) as OutputSpec,
    job: async (p: JobPlan) => {
      plan = p;
      return { results: [], failures: [], cancelled: false, elapsedMs: 0 };
    },
  } as unknown as ActionCtx;
  await item.run(ctx);
  if (!plan) throw new Error(`${id} ran no command`);
  return plan;
}

/** The arguments each backend command takes, besides the job id (src-tauri/src/cmd/merge). */
const SIGNATURES: Record<string, string[]> = {
  merge_presentations: ['inputs', 'output'],
  split_presentation: ['inputs', 'output'],
  merge_spreadsheets: ['inputs', 'mode', 'output'],
  split_spreadsheet: ['inputs', 'output'],
  join_media: ['inputs', 'output'],
  stitch_images: ['direction', 'inputs', 'output'],
  join_text: ['inputs', 'output'],
  contact_sheet: ['inputs', 'opts', 'output'],
};

describe('every merge petal asks the backend for what it takes', () => {
  const cases: Array<[string, FileInfo[], string]> = [
    ['slides:merge', [file('a.pptx', 'document'), file('b.pptx', 'document')], 'merge_presentations'],
    ['slides:split', [file('a.pptx', 'document')], 'split_presentation'],
    ['sheets:merge', [file('a.xlsx', 'document'), file('b.csv', 'data')], 'merge_spreadsheets'],
    ['sheets:stack', [file('a.csv', 'data'), file('b.csv', 'data')], 'merge_spreadsheets'],
    ['sheets:split', [file('a.xlsx', 'document')], 'split_spreadsheet'],
    ['media:join', [file('a.mp3', 'audio'), file('b.mp3', 'audio')], 'join_media'],
    ['image:stitch-v', [file('a.png', 'image'), file('b.png', 'image')], 'stitch_images'],
    ['image:stitch-h', [file('a.png', 'image'), file('b.png', 'image')], 'stitch_images'],
    ['image:contact', [file('a.png', 'image'), file('b.png', 'image')], 'contact_sheet'],
    ['text:join', [file('a.md', 'text'), file('b.md', 'text')], 'join_text'],
  ];
  for (const [id, files, command] of cases) {
    it(id, async () => {
      const plan = await planOf(id, files);
      expect(plan.command).toBe(command);
      expect(Object.keys(plan.args).sort()).toEqual(SIGNATURES[command]);
      expect(plan.args.inputs).toEqual(files.map((f) => f.path));
    });
  }

  it('merges are saved beside the first file, named after it', async () => {
    const plan = await planOf('slides:merge', [file('Q1.pptx', 'document'), file('Q2.pptx', 'document'), file('Q3.pptx', 'document')]);
    expect((plan.args.output as OutputSpec).filename).toBe('Q1 + 2 more');
  });

  it('the two spreadsheet merges differ only in their mode', async () => {
    const files = [file('a.csv', 'data'), file('b.csv', 'data')];
    expect((await planOf('sheets:merge', files)).args.mode).toBe('sheets');
    expect((await planOf('sheets:stack', files)).args.mode).toBe('rows');
  });

  it('stitching passes its direction', async () => {
    const files = [file('a.png', 'image'), file('b.png', 'image')];
    expect((await planOf('image:stitch-v', files)).args.direction).toBe('vertical');
    expect((await planOf('image:stitch-h', files)).args.direction).toBe('horizontal');
  });
});
