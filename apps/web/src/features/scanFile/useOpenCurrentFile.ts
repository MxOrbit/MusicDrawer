import { useNavigate, useSearchParams } from 'react-router';
import { libraryHref } from '../shell/FolderTree';
import { useShell } from '../shell/ShellContext';
import { parentPath } from '../library/paths';

/** Where the inspector that offers the scan was opened. */
export type ScanContext = 'library' | 'job';

/**
 * Opens a file by ID in the inspector, as a file of its own. It passes no list row, so nothing a
 * list or a job recorded for another file is shown with it.
 *
 * In the library the ID replaces `?file=` of the address. From a job the file belongs to the
 * library, so the address becomes the library URL of its folder and file. That is a new history
 * entry. The job's own address, with its open row, stays behind it and Back returns to it.
 */
export function useOpenCurrentFile(context: ScanContext) {
  const { open } = useShell();
  const navigate = useNavigate();
  const [, setParams] = useSearchParams();

  return (file: { id: string; path: string }) => {
    if (context === 'job') {
      navigate(`${libraryHref(parentPath(file.path))}&file=${encodeURIComponent(file.id)}`);
    } else {
      setParams((previous) => {
        const next = new URLSearchParams(previous);
        next.set('file', file.id);
        return next;
      }, { replace: true });
    }
    open({ mode: 'file', fileId: file.id, rowKey: file.id });
  };
}
