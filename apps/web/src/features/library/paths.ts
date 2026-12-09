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

function directorySegments(path: string): string[] {
  return path.split('/').filter((segment) => segment !== '');
}

function isWithin(directory: string, filePath: string): boolean {
  const scope = directorySegments(directory);
  const file = directorySegments(filePath);
  return file.length > scope.length && scope.every((segment, index) => file[index] === segment);
}

/** Returns the deepest folder that contains every file, or the music root when they share none. */
export function commonDirectory(filePaths: readonly string[]): string {
  const [first, ...rest] = filePaths.map((path) => directorySegments(splitFilePath(path).directory));
  let common = first ?? [];
  for (const segments of rest) {
    const sharedLength = common.findIndex((segment, index) => segments[index] !== segment);
    common = sharedLength < 0 ? common : common.slice(0, sharedLength);
  }
  return common.join('/');
}

/**
 * Picks the folder to submit with an explicit file selection. Files moved out of the source folder by an
 * earlier job need a wider scope, because the server requires every path to be inside the job folder.
 */
export function scopeDirectoryFor(sourceDirectory: string, filePaths: readonly string[]): string {
  return filePaths.every((path) => isWithin(sourceDirectory, path)) ? sourceDirectory : commonDirectory(filePaths);
}
