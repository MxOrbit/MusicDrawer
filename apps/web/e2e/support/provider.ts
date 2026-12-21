import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { FIXTURE_ALBUM, FIXTURE_ARTIST, SINGLE_DURATION_MS, SINGLES } from './fixture.ts';

const RELEASE_ID = '2b3c4d5e-6f70-4a81-9b92-a3b4c5d6e7f8';

function recordingId(index: number): string {
  return `7a1f0c2e-3d4b-4e5f-8a6b-00000000010${index}`;
}

function artistCredit() {
  return [{ name: FIXTURE_ARTIST }];
}

const knownSongs = SINGLES.filter((single) => single.track !== null).map((single, index) => ({
  id: recordingId(index),
  title: single.title,
  track: single.track as number,
}));

function recordingJson(song: (typeof knownSongs)[number]) {
  return {
    id: song.id,
    title: song.title,
    length: SINGLE_DURATION_MS,
    'artist-credit': artistCredit(),
    releases: [{ id: RELEASE_ID, title: FIXTURE_ALBUM }],
  };
}

function releaseJson() {
  return {
    id: RELEASE_ID,
    title: FIXTURE_ALBUM,
    date: '2020-01-01',
    'artist-credit': artistCredit(),
    media: [
      {
        position: 1,
        tracks: knownSongs.map((song) => ({
          position: song.track,
          title: song.title,
          length: SINGLE_DURATION_MS,
          recording: { id: song.id, title: song.title, 'artist-credit': artistCredit() },
        })),
      },
    ],
  };
}

function releaseBrowseJson(recording: string) {
  const known = knownSongs.some((song) => song.id === recording);
  return {
    'release-count': known ? 1 : 0,
    'release-offset': 0,
    releases: known ? [{ id: RELEASE_ID, title: FIXTURE_ALBUM }] : [],
  };
}

function releaseSearchJson(query: string) {
  const matches = query.includes(FIXTURE_ALBUM);
  const releases = matches
    ? [
        {
          id: RELEASE_ID,
          title: FIXTURE_ALBUM,
          date: '2020-01-01',
          country: 'XW',
          'artist-credit': artistCredit(),
          'label-info': [{ 'catalog-number': 'FX-1' }],
          media: [{ position: 1, format: 'CD' }],
        },
      ]
    : [];
  return { count: releases.length, offset: 0, releases };
}

function searchResults(query: string) {
  const matches = knownSongs.filter((song) => query.includes(song.title) || query.includes(song.id));
  return { count: matches.length, recordings: matches.map(recordingJson) };
}

/** Serves the MusicBrainz, Cover Art Archive and LRCLIB endpoints used by tagging, on loopback only. */
export function startProviderFixture(): Promise<{ origin: string; server: Server }> {
  const server = createServer((request, response) => {
    const url = new URL(request.url ?? '/', 'http://127.0.0.1');
    const sendJson = (body: unknown) => {
      response.writeHead(200, { 'content-type': 'application/json' });
      response.end(JSON.stringify(body));
    };

    if (url.pathname === '/api/search') {
      const trackName = url.searchParams.get('track_name');
      const artistName = url.searchParams.get('artist_name');
      const song = { trackName, artistName, duration: 5, instrumental: false };
      sendJson(trackName === 'Bench 2' && artistName === 'Bench Artist' ? [
        { ...song, id: 123, syncedLyrics: '[la:jpn]\n[00:01.00]あしたもここで会いましょう\n[00:03.00]そよ風が吹いている' },
        { ...song, id: 124, syncedLyrics: '[la:zho]\n[00:01.00]微风吹过安静的湖面\n[00:03.00]远方的灯火慢慢亮起' },
      ] : []);
    } else if (url.pathname === '/ws/2/recording') {
      sendJson(searchResults(url.searchParams.get('query') ?? ''));
    } else if (url.pathname === '/ws/2/release' && url.searchParams.has('query')) {
      sendJson(releaseSearchJson(url.searchParams.get('query') ?? ''));
    } else if (url.pathname === '/ws/2/release') {
      sendJson(releaseBrowseJson(url.searchParams.get('recording') ?? ''));
    } else if (url.pathname === `/ws/2/release/${RELEASE_ID}`) {
      sendJson(releaseJson());
    } else {
      response.writeHead(404);
      response.end();
    }
  });

  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(Number(process.env.E2E_PROVIDER_PORT ?? 0), '127.0.0.1', () => {
      const { port } = server.address() as AddressInfo;
      resolve({ origin: `http://127.0.0.1:${port}`, server });
    });
  });
}
