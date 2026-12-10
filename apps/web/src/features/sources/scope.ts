import type { Source } from '../../api/types';

function containsFolder(parent: string, child: string): boolean {
  return parent !== child && (parent === '' || child.startsWith(`${parent}/`));
}

export function folderScope(directory: string, sources: readonly Source[]) {
  let parent: Source | undefined;
  const children: Source[] = [];
  for (const source of sources) {
    const candidate = source.config.directory;
    if (containsFolder(candidate, directory) && (parent === undefined || candidate.length > parent.config.directory.length)) {
      parent = source;
    }
    if (containsFolder(directory, candidate)) {
      children.push(source);
    }
  }
  children.sort((left, right) => left.config.directory.localeCompare(right.config.directory));
  return { parent, children };
}
