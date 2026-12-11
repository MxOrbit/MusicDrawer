import { useNavigate } from 'react-router';
import { libraryHref } from '../shell/FolderTree';
import { useShell } from '../shell/ShellContext';
import { parentPath } from '../library/paths';

/**
 * Opens a file by ID in the inspector, as a file of its own. It passes no list row, so nothing a
 * job recorded for another file is shown with it.
 *
 * The file belongs to the library, so the address becomes the library URL of its folder and file.
 * That is a new history entry. The job's own address, with its open row, stays behind it and Back
 * returns to it.
 */
export function useOpenCurrentFile() {
  const { open } = useShell();
  const navigate = useNavigate();

  return (file: { id: string; path: string }) => {
    navigate(`${libraryHref(parentPath(file.path))}&file=${encodeURIComponent(file.id)}`);
    open({ mode: 'file', fileId: file.id, rowKey: file.id });
  };
}
