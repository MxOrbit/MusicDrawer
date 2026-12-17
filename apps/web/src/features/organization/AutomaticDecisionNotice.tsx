import { Group, Text } from '@mantine/core';
import { IconAlertTriangle } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { MotionDisclosure } from '../../app/MotionDisclosure';
import classes from './AutomaticDecisionNotice.module.css';

interface AutomaticDecisionNoticeProps {
  recommendations?: boolean;
  attachments?: boolean;
  tags?: boolean;
  archiveSelection?: boolean;
  archiveMerge?: boolean;
  archiveLink?: boolean;
  archiveUnify?: boolean;
  archiveDelete?: boolean;
}

export function AutomaticDecisionNotice({
  recommendations, attachments, tags, archiveSelection, archiveMerge, archiveLink, archiveUnify, archiveDelete,
}: AutomaticDecisionNoticeProps) {
  const { t } = useTranslation();
  const open = Boolean(recommendations || attachments || tags || archiveSelection || archiveMerge || archiveLink || archiveUnify || archiveDelete);

  return (
    <MotionDisclosure open={open} className={classes.disclosure}>
      <Group gap="xs" align="flex-start" wrap="nowrap" role="note" aria-label={t('automaticDecision.warning')}
        className={classes.notice} data-severity={attachments || archiveDelete ? 'destructive' : undefined}>
        <IconAlertTriangle size={16} className={classes.icon} aria-hidden />
        <Text size="sm" className={classes.text}>
          <strong>{t('automaticDecision.warning')}</strong>
          {recommendations ? ` ${t('automaticDecision.recommendations')}` : null}
          {archiveSelection ? ` ${t('musicArchive.selection.risk.choose')}` : null}
          {archiveMerge ? ` ${t('musicArchive.selection.risk.merge')}` : null}
          {archiveLink ? ` ${t('musicArchive.selection.risk.link')}` : null}
          {attachments ? ` ${t('automaticDecision.attachments')}` : null}
          {tags ? ` ${t('automaticDecision.tags')}` : null}
          {archiveUnify ? ` ${t('musicArchive.selection.risk.unify')}` : null}
          {archiveDelete ? <> <strong>{t('musicArchive.selection.risk.delete')}</strong></> : null}
        </Text>
      </Group>
    </MotionDisclosure>
  );
}
