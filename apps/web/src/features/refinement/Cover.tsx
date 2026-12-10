import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { RefinementFile } from '../../api/refinement';
import { baseName } from '../library/paths';
import classes from './Cover.module.css';

/** Shows the cover embedded in a file. The preview is read-only. */
export function Cover({ file }: { file: RefinementFile }) {
  const { t } = useTranslation();
  const api = useApi();
  const [failed, setFailed] = useState(false);
  const url = api.refinementCoverUrl(file.path, file.revision);

  useEffect(() => setFailed(false), [url]);

  if (!file.has_cover || failed) {
    return (
      <div className={classes.empty} role="img" aria-label={t('refinement.noCover')}>
        {t('refinement.noCover')}
      </div>
    );
  }
  return (
    <img
      className={classes.cover}
      src={url}
      alt={t('refinement.coverOf', { name: baseName(file.path) })}
      onError={() => setFailed(true)}
    />
  );
}
