export function baseName(path: string): string {
  const segments = path.split(/[\\/]/).filter((segment) => segment !== '');
  return segments[segments.length - 1] ?? path;
}

export function parentPath(path: string): string {
  const segments = path.split('/').filter((segment) => segment !== '');
  return segments.slice(0, -1).join('/');
}

export function pathSegments(path: string): { name: string; path: string }[] {
  const names = path.split('/').filter((segment) => segment !== '');
  return names.map((name, index) => ({ name, path: names.slice(0, index + 1).join('/') }));
}

export function splitFilePath(path: string): { directory: string; name: string } {
  const separatorIndex = Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'));
  return separatorIndex < 0
    ? { directory: '', name: path }
    : { directory: path.slice(0, separatorIndex), name: path.slice(separatorIndex + 1) };
}
