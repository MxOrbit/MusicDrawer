import type { CleanupCandidate, CleanupEntry, CleanupRequest } from '../../api/cleanup';
import { containsMember, type CleanupMemberSelection } from './view';

export interface CleanupConfirmation {
  request: CleanupRequest;
  members: CleanupMemberSelection[];
  paths: string[];
  unknownPaths: number;
  removesEntries: boolean;
  includesContents: boolean;
  removesLink: boolean;
  editsEmbeddedLyrics: boolean;
}

function requestId(): string {
  // This also works on music servers served over HTTP on a local network.
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6]! & 0x0f) | 0x40;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function snapshotCleanup(
  selected: readonly string[],
  members: readonly CleanupMemberSelection[],
  visibleCandidates: readonly CleanupCandidate[],
): CleanupConfirmation {
  const ids = new Set(selected);
  const candidates = new Map(visibleCandidates.map((candidate) => [candidate.id, candidate]));
  const items: CleanupRequest['items'] = [];
  const confirmedMembers: CleanupMemberSelection[] = [];
  const paths: string[] = [];
  let removesEntries = false;
  let includesContents = false;
  let removesLink = false;
  let editsEmbeddedLyrics = false;

  function addPath(entry: (Pick<CleanupEntry, 'path' | 'kind' | 'preview'> & Partial<Pick<CleanupCandidate, 'member_count' | 'categories'>>) | undefined) {
    if (entry === undefined) {
      // Select all returns IDs across pages. Disclose every effect that those IDs could include.
      removesEntries = includesContents = removesLink = editsEmbeddedLyrics = true;
      return;
    }
    paths.push(entry.path);
    if (entry.kind === 'directory') {
      removesEntries = true;
      if (entry.member_count !== 0) includesContents = removesLink = true;
    } else if (entry.kind === 'symlink') {
      removesLink = true;
    } else if (entry.preview === 'embedded_lyrics' || entry.categories?.includes('empty_embedded_lyrics')) {
      editsEmbeddedLyrics = true;
    } else {
      removesEntries = true;
    }
  }

  for (const id of ids) {
    items.push({ candidate_id: id });
    addPath(candidates.get(id));
  }
  const seenMembers = new Set<string>();
  for (const member of members) {
    if (ids.has(member.candidate)) continue;
    const key = `${member.candidate}/${member.id}`;
    if (seenMembers.has(key) || members.some((parent) =>
      parent.candidate === member.candidate && containsMember(parent, member.path),
    )) continue;
    seenMembers.add(key);
    items.push({ candidate_id: member.candidate, member_id: member.id });
    confirmedMembers.push(member);
    addPath(member);
  }

  return {
    request: { request_id: requestId(), items },
    members: confirmedMembers,
    paths,
    unknownPaths: items.length - paths.length,
    removesEntries,
    includesContents,
    removesLink,
    editsEmbeddedLyrics,
  };
}
