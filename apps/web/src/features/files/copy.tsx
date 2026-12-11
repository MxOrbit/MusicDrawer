import { useCallback, useState, type ReactNode } from 'react';
import { useTranslation } from 'react-i18next';
import { CopyPathsModal } from '../jobs/CopyPathsModal';

async function writeClipboard(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/**
 * Copies paths one per line and reports the outcome through `onNotice`. When the browser refuses
 * clipboard access, a dialog with the text lets the user copy it by hand. `dialog` belongs somewhere
 * in the page.
 */
export function useCopyPaths(onNotice: (message: string) => void): { copy: (paths: readonly string[]) => Promise<void>; dialog: ReactNode } {
  const { t } = useTranslation();
  const [manualText, setManualText] = useState<string | null>(null);

  const copy = useCallback(
    async (paths: readonly string[]) => {
      if (paths.length === 0) {
        onNotice(t('selection.nothingToCopy'));
        return;
      }
      const text = paths.join('\n');
      if (await writeClipboard(text)) {
        onNotice(t('selection.copied', { count: paths.length }));
      } else {
        onNotice('');
        setManualText(text);
      }
    },
    [t, onNotice],
  );

  return { copy, dialog: <CopyPathsModal text={manualText} onClose={() => setManualText(null)} /> };
}
