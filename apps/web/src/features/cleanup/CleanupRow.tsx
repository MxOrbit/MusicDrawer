import { ActionIcon, Badge, Button, Checkbox, Text, UnstyledButton, VisuallyHidden } from '@mantine/core';
import { IconChevronDown, IconChevronRight } from '@tabler/icons-react';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { CleanupCandidate, CleanupEntry, CleanupStatus } from '../../api/cleanup';
import { useFormatters } from '../../i18n/format';
import { CleanupItemResult } from './CleanupItemResult';
import classes from './Cleanup.module.css';

const STATUS_COLORS: Record<CleanupStatus, string> = {
  pending: 'gray',
  needs_confirmation: 'yellow',
  scan_issue: 'red',
  cleaned_automatically: 'green',
  cleaned_manually: 'green',
  invalidated: 'orange',
  failed: 'red',
};

export function CleanupFindings({ findings, compact = false }: { findings: CleanupCandidate['findings']; compact?: boolean }) {
  const { t } = useTranslation();
  if (findings.length === 0) return null;
  return (
    <ul className={classes.findings}>
      {(compact ? findings.slice(0, 1) : findings).map(({ kind, path, detail }, index) => (
        <li key={`${kind}:${path}:${index}`}>
          {t(`cleanup.finding.${kind}`)}
          {path ? <> · <bdi>{path}</bdi></> : null}
          {detail ? <> · <bdi>{detail}</bdi></> : null}
        </li>
      ))}
      {compact && findings.length > 1 ? <li>{t('cleanup.moreFindings', { number: findings.length - 1 })}</li> : null}
    </ul>
  );
}

interface CleanupRowProps {
  entry: CleanupEntry;
  candidate?: CleanupCandidate;
  selection?: { checked: boolean; indeterminate?: boolean; covered?: boolean; onChange: (checked: boolean) => void };
  expansion?: { open: boolean; controls?: string; onChange: () => void };
  onOpen: () => void;
  onCleanup?: () => void;
}

export function CleanupRow({ entry, candidate, selection, expansion, onOpen, onCleanup }: CleanupRowProps) {
  const { t } = useTranslation();
  const format = useFormatters();
  const coveredId = useId();
  const labelPath = entry.path || t('directoryPicker.root');
  const slash = entry.path.lastIndexOf('/');
  const name = slash === -1 ? labelPath : entry.path.slice(slash + 1);
  const directory = slash >= 0 ? entry.path.slice(0, slash) : '';

  return (
    <div className={classes.row} data-member={candidate === undefined || undefined}>
      <div className={classes.rowControls}>
        {selection ? <Checkbox
          checked={selection.checked}
          indeterminate={selection.indeterminate}
          disabled={selection.covered}
          aria-label={t('cleanup.selectPath', { path: labelPath })}
          aria-describedby={selection.covered ? coveredId : undefined}
          onChange={(event) => selection.onChange(event.currentTarget.checked)}
        /> : null}
      </div>
      <div className={classes.rowBody}>
        <div className={classes.rowHeading}>
          <UnstyledButton className={classes.entryName} aria-label={t('cleanup.openPath', { path: labelPath })}
            onClick={onOpen} aria-haspopup="dialog"><bdi>{name}</bdi></UnstyledButton>
          {candidate ? <Badge color={STATUS_COLORS[candidate.status]} variant="light" size="sm" className={classes.badge}>
            {t(`cleanup.status.${candidate.status}`)}
          </Badge> : null}
        </div>
        {directory ? <div className={classes.parentPath}><bdi>{directory}</bdi></div> : null}
        <div className={classes.metadata}>
          {candidate?.categories.length ? candidate.categories.map((category) => (
            <Badge key={category} color="gray" variant="outline" size="sm" className={classes.badge}>{t(`cleanup.category.${category}`)}</Badge>
          )) : <Text size="xs">{t(`cleanup.kind.${entry.kind}`)}</Text>}
          <Text size="xs">{entry.bytes == null ? t('cleanup.unknownSize') : format.fileSize(entry.bytes)}</Text>
          {entry.modified_at == null ? null : <Text size="xs">{format.dateTime(entry.modified_at)}</Text>}
          {candidate && candidate.member_count > 0 ? <Text size="xs">{t('cleanup.memberCount', { number: candidate.member_count })}</Text> : null}
        </div>
        {selection?.covered ? <VisuallyHidden id={coveredId}>{t('cleanup.includedWithDirectory')}</VisuallyHidden> : null}
        {candidate ? <CleanupFindings findings={candidate.findings} compact /> : null}
        {entry.result ? <CleanupItemResult result={entry.result} path={entry.path} /> : null}
      </div>
      <div className={classes.rowActions}>
        {onCleanup ? (
          <Button size="compact-xs" variant="subtle" color="red" aria-label={t('cleanup.cleanPath', { path: labelPath })}
            onClick={onCleanup} aria-haspopup="dialog">{t('cleanup.cleanItem')}</Button>
        ) : null}
        {expansion ? <ActionIcon
          variant="subtle"
          size="lg"
          aria-expanded={expansion.open}
          aria-controls={expansion.controls}
          aria-label={t(expansion.open ? 'cleanup.hideMembers' : 'cleanup.showMembers', { path: labelPath })}
          onClick={expansion.onChange}
        >
          {expansion.open ? <IconChevronDown size={18} aria-hidden /> : <IconChevronRight size={18} aria-hidden />}
        </ActionIcon> : null}
      </div>
    </div>
  );
}
