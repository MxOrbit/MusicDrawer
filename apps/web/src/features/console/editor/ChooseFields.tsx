import { Alert, Checkbox } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { fieldReach, releaseValue, type Reach } from './reach';
import type { Matches } from './matching';
import type { EditField, EditorRelease, FileRecord } from './types';
import classes from './ChooseFields.module.css';

interface ChooseFieldsProps {
  release: EditorRelease;
  matches: Matches;
  /** The files that can be edited now. */
  records: readonly FileRecord[];
  provided: { common: EditField[]; track: EditField[] };
  checked: ReadonlySet<EditField>;
  onToggle: (field: EditField, on: boolean) => void;
}

/** Lets the user pick which release fields to write and shows how many files each one reaches. */
export function ChooseFields({ release, matches, records, provided, checked, onToggle }: ChooseFieldsProps) {
  const { t } = useTranslation();
  const matchedCount = records.filter((record) => matches[record.id]?.confirmed === true).length;
  const hasUnmatched = matchedCount < records.length;

  function reachText(reach: Reach): string {
    const files = t('editorCommon.fileCount', { count: reach.files });
    return reach.replaces === null
      ? t('editorCommon.reachFiles', { files })
      : t('editorCommon.reachReplaces', { files, values: t('editorCommon.valueCount', { count: reach.replaces }) });
  }

  function lines(field: EditField, common: boolean): string[] {
    if (!common || !hasUnmatched) {
      return [reachText(fieldReach(field, 'matched', release, matches, records))];
    }
    if (matchedCount === 0) {
      return [t('releaseMatch.reachAll', { reach: reachText(fieldReach(field, 'all', release, matches, records)) })];
    }
    return [
      t('releaseMatch.reachMatched', { reach: reachText(fieldReach(field, 'matched', release, matches, records)) }),
      t('releaseMatch.reachAll', { reach: reachText(fieldReach(field, 'all', release, matches, records)) }),
    ];
  }

  function item(field: EditField, common: boolean) {
    const value = common ? releaseValue(release, field, null) : null;
    return (
      <li key={field} className={classes.item}>
        <Checkbox
          checked={checked.has(field)}
          onChange={(event) => onToggle(field, event.currentTarget.checked)}
          label={value === null ? t(`editorCommon.fields.${field}`) : `${t(`editorCommon.fields.${field}`)}: ${value}`}
        />
        {lines(field, common).map((line) => (
          <p key={line} className={classes.reach}>
            {line}
          </p>
        ))}
      </li>
    );
  }

  if (provided.common.length === 0 && provided.track.length === 0) {
    return (
      <Alert color="yellow" variant="light" p="xs">
        {t('releaseMatch.noFieldsProvided')}
      </Alert>
    );
  }

  return (
    <div className={classes.stack}>
      {provided.common.length === 0 ? null : (
        <section>
          <h3 className={classes.heading}>{t('releaseMatch.releaseFields')}</h3>
          <p className={classes.note}>{t('releaseMatch.releaseFieldsNote')}</p>
          <ul className={classes.group} aria-label={t('releaseMatch.releaseFields')}>
            {provided.common.map((field) => item(field, true))}
          </ul>
        </section>
      )}
      {provided.track.length === 0 ? null : (
        <section>
          <h3 className={classes.heading}>{t('releaseMatch.trackFields')}</h3>
          <p className={classes.note}>{t('releaseMatch.trackFieldsNote')}</p>
          <ul className={classes.group} aria-label={t('releaseMatch.trackFields')}>
            {provided.track.map((field) => item(field, false))}
          </ul>
        </section>
      )}
    </div>
  );
}
