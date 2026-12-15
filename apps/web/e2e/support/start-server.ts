import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdirSync, rmSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { writeFixtureLibrary } from './fixture.ts';
import { startProviderFixture } from './provider.ts';
import { runWorkDirectory } from './run.ts';

const repositoryRoot = resolve(fileURLToPath(new URL('.', import.meta.url)), '../../../..');
process.env.E2E_RUN_TOKEN ??= randomUUID();
const workDirectory = runWorkDirectory();
// Fails with EEXIST when the path is already taken, so only a directory created here is ever deleted.
mkdirSync(workDirectory);
const musicRoot = join(workDirectory, 'music');
writeFixtureLibrary(musicRoot);
const provider = await startProviderFixture();

const serverBinary = process.env.E2E_SERVER_BIN;
const serverArgs = serverBinary ? [] : ['run', '--locked', '--quiet', '--bin', 'musicdrawer'];
const server = spawn(serverBinary || 'cargo', serverArgs, {
  cwd: repositoryRoot,
  stdio: 'inherit',
  env: {
    ...process.env,
    MUSIC_ROOT: musicRoot,
    MUSICBRAINZ_BASE_URL: provider.origin,
    COVER_ART_BASE_URL: provider.origin,
    LRCLIB_BASE_URL: provider.origin,
    QQMUSIC_BASE_URL: provider.origin,
    NETEASE_BASE_URL: provider.origin,
    KUGOU_BASE_URL: provider.origin,
    MIGU_BASE_URL: provider.origin,
    KUWO_BASE_URL: provider.origin,
    DISCOGS_TOKEN: '',
    ACOUSTID_API_KEY: '',
    ACOUSTID_USER_KEY: '',
    DATABASE_URL: `sqlite://${join(workDirectory, 'musicdrawer.db')}?mode=rwc`,
    CLEANUP_GRACE_HOURS: '0',
    BIND_ADDR: process.env.E2E_BIND_ADDR ?? '127.0.0.1:3100',
    STATIC_DIR: join(repositoryRoot, 'apps/web/dist'),
  },
});

function shutdown(): void {
  server.kill('SIGTERM');
}

process.on('SIGTERM', shutdown);
process.on('SIGINT', shutdown);
server.on('exit', (code) => {
  rmSync(workDirectory, { recursive: true, force: true });
  process.exit(code ?? 0);
});
