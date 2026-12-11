export type ScanPathProblem = 'required' | 'absolute' | 'invalid';

/**
 * Checks a path typed for a single-file scan. The path is relative to the music root. The server
 * decides whether a well-formed path names a known, readable file.
 */
export function checkScanPath(input: string): { path: string } | { problem: ScanPathProblem } {
  const path = input.trim();
  if (path === '') return { problem: 'required' };
  if (path.startsWith('/') || path.startsWith('\\')) return { problem: 'absolute' };
  // eslint-disable-next-line no-control-regex
  if (path.includes('\\') || /[\u0000-\u001f]/.test(path)) return { problem: 'invalid' };
  const wholeSegments = path.split('/').every((segment) => segment !== '' && segment !== '.' && segment !== '..');
  return wholeSegments ? { path } : { problem: 'invalid' };
}

/** The text the path field starts with, the current folder followed by a slash so a name can be typed. */
export function prefillPath(directory: string): string {
  return directory === '' ? '' : `${directory}/`;
}
