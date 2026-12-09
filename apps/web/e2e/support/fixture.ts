import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export const FIXTURE_DIRECTORY = 'Inbox';
export const UNTAGGED_FILES = 520;
export const TITLED_FILES = 40;
export const COLLISION_PAIRS = 3;
export const BROKEN_FILES = 1;

export const SINGLES_DIRECTORY = 'Singles';
export const SINGLE_DURATION_MS = 3000;
export const FIXTURE_ARTIST = 'Fixture Artist';
export const FIXTURE_ALBUM = 'Fixture Album';

/** Files with an artist and title only. A track number means the provider fixture knows the recording. */
export const SINGLES = [
  { file: 'single-a.wav', title: 'Alpha', track: 1 },
  { file: 'single-b.wav', title: 'Beta', track: 2 },
  { file: 'single-c.wav', title: 'Gamma', track: 3 },
  { file: 'single-d.wav', title: 'Unlisted', track: null },
] as const;

export const EXPECTED_RENAME = {
  updated: TITLED_FILES + COLLISION_PAIRS,
  skipped: UNTAGGED_FILES + COLLISION_PAIRS,
  failed: BROKEN_FILES,
  missingTags: UNTAGGED_FILES,
};

export const EXPECTED_SCAN = {
  read: UNTAGGED_FILES + TITLED_FILES + COLLISION_PAIRS * 2,
  failed: BROKEN_FILES,
};

function id3TextFrame(id: string, text: string): Buffer {
  const body = Buffer.concat([Buffer.from([0]), Buffer.from(text, 'latin1')]);
  const header = Buffer.alloc(10);
  header.write(id, 0, 'latin1');
  header.writeUInt32BE(body.length, 4);
  return Buffer.concat([header, body]);
}

function syncsafe(value: number): Buffer {
  return Buffer.from([(value >> 21) & 0x7f, (value >> 14) & 0x7f, (value >> 7) & 0x7f, value & 0x7f]);
}

function id3Chunk(artist: string, title: string): Buffer {
  const frames = Buffer.concat([id3TextFrame('TPE1', artist), id3TextFrame('TIT2', title)]);
  const tag = Buffer.concat([Buffer.from([0x49, 0x44, 0x33, 3, 0, 0]), syncsafe(frames.length), frames]);
  const padded = tag.length % 2 === 0 ? tag : Buffer.concat([tag, Buffer.from([0])]);
  const header = Buffer.alloc(8);
  header.write('ID3 ', 0, 'latin1');
  header.writeUInt32LE(tag.length, 4);
  return Buffer.concat([header, padded]);
}

export function wavFile(tags?: { artist: string; title: string }, durationMs = 1): Buffer {
  const pcmBytes = (durationMs * 16000) / 1000;
  const format = Buffer.alloc(24);
  format.write('fmt ', 0, 'latin1');
  format.writeUInt32LE(16, 4);
  format.writeUInt16LE(1, 8);
  format.writeUInt16LE(1, 10);
  format.writeUInt32LE(8000, 12);
  format.writeUInt32LE(16000, 16);
  format.writeUInt16LE(2, 20);
  format.writeUInt16LE(16, 22);
  const dataHeader = Buffer.alloc(8);
  dataHeader.write('data', 0, 'latin1');
  dataHeader.writeUInt32LE(pcmBytes, 4);
  const chunks = [format, dataHeader, Buffer.alloc(pcmBytes), ...(tags ? [id3Chunk(tags.artist, tags.title)] : [])];
  const body = Buffer.concat([Buffer.from('WAVE', 'latin1'), ...chunks]);
  const riff = Buffer.alloc(8);
  riff.write('RIFF', 0, 'latin1');
  riff.writeUInt32LE(body.length, 4);
  return Buffer.concat([riff, body]);
}

export function writeFixtureLibrary(musicRoot: string): void {
  const inbox = join(musicRoot, FIXTURE_DIRECTORY);
  mkdirSync(inbox, { recursive: true });
  mkdirSync(join(musicRoot, 'Archive'), { recursive: true });

  for (let index = 0; index < UNTAGGED_FILES; index += 1) {
    writeFileSync(join(inbox, `untagged-${String(index).padStart(4, '0')}.wav`), wavFile());
  }
  for (let index = 0; index < TITLED_FILES; index += 1) {
    const title = `Song ${String(index).padStart(3, '0')}`;
    writeFileSync(join(inbox, `titled-${String(index).padStart(3, '0')}.wav`), wavFile({ artist: 'Fixture Band', title }));
  }
  for (let pair = 0; pair < COLLISION_PAIRS; pair += 1) {
    const tags = { artist: 'Twin Band', title: `Twin ${pair}` };
    writeFileSync(join(inbox, `twin-${pair}-a.wav`), wavFile(tags));
    writeFileSync(join(inbox, `twin-${pair}-b.wav`), wavFile(tags));
  }
  const singles = join(musicRoot, SINGLES_DIRECTORY);
  mkdirSync(singles, { recursive: true });
  for (const single of SINGLES) {
    writeFileSync(join(singles, single.file), wavFile({ artist: FIXTURE_ARTIST, title: single.title }, SINGLE_DURATION_MS));
  }
  for (let index = 0; index < BROKEN_FILES; index += 1) {
    writeFileSync(join(inbox, `broken-${index}.mp3`), 'not audio');
  }
}
