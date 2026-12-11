import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useEditorApi } from './queries';
import type { EditorFile } from './types';
import classes from './Cover.module.css';

function baseName(path: string): string {
  return path.slice(path.lastIndexOf('/') + 1);
}

/** Shows the cover embedded in a file as stored. Editing tags does not change it. */
export function Cover({ file }: { file: EditorFile }) {
  const { t } = useTranslation();
  const api = useEditorApi();
  const [failed, setFailed] = useState(false);
  const url = api.refinementCoverUrl(file.file_id, file.revision);

  useEffect(() => setFailed(false), [url]);

  if (!file.has_cover || failed) {
    return (
      <div className={classes.empty} role="img" aria-label={t('fileEdit.noCover')}>
        {t('fileEdit.noCover')}
      </div>
    );
  }
  return <img className={classes.cover} src={url} alt={t('fileEdit.coverOf', { name: baseName(file.path) })} onError={() => setFailed(true)} />;
}
