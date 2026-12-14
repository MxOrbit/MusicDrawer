import { Group, Text } from '@mantine/core';
import { IconAlertTriangle } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import classes from './AutomaticDecisionNotice.module.css';

interface AutomaticDecisionNoticeProps {
  recommendations?: boolean;
  attachments?: boolean;
  tags?: boolean;
}

export function AutomaticDecisionNotice({ recommendations, attachments, tags }: AutomaticDecisionNoticeProps) {
  const { t } = useTranslation();
  if (!recommendations && !attachments && !tags) return null;

  return (
    <Group gap="xs" align="flex-start" wrap="nowrap" role="note" aria-label={t('automaticDecision.warning')} className={classes.notice}>
      <IconAlertTriangle size={16} className={classes.icon} aria-hidden />
      <Text size="sm" className={classes.text}>
        <strong>{t('automaticDecision.warning')}</strong>
        {recommendations ? ` ${t('automaticDecision.recommendations')}` : null}
        {attachments ? ` ${t('automaticDecision.attachments')}` : null}
        {tags ? ` ${t('automaticDecision.tags')}` : null}
      </Text>
    </Group>
  );
}
