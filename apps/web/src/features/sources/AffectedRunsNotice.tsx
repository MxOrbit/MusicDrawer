import { Alert, Anchor, Group, Stack, Text } from '@mantine/core';
import { Link } from 'react-router';
import { useTranslation } from 'react-i18next';
import classes from './SourcesPanel.module.css';

export interface AutomationNotice {
  message: string;
  affectedRuns: readonly string[];
}

export function AffectedRunsNotice({ notice, onClose, preserveDraft = false }: {
  notice: AutomationNotice;
  onClose: () => void;
  preserveDraft?: boolean;
}) {
  const { t } = useTranslation();
  const count = notice.affectedRuns.length;

  return (
    <Alert color={count > 0 ? 'blue' : 'teal'} role="status" withCloseButton
      closeButtonLabel={t('rules.dismiss')} onClose={onClose} className={classes.notice}>
      <Stack gap={4}>
        <Text size="sm" fw={500}>{t(notice.message)}</Text>
        {count > 0 ? (
          <>
            <Text size="sm">{t('sources.notice.affected', { count })}</Text>
            <Group gap="xs">
              {notice.affectedRuns.map((id, index) => (
                <Anchor key={id} component={Link} to={`/jobs/${encodeURIComponent(id)}`} size="sm"
                  target={preserveDraft ? '_blank' : undefined} rel={preserveDraft ? 'noopener' : undefined}
                  onClick={preserveDraft ? undefined : onClose}>
                  {t(count === 1 ? 'sources.notice.view' : 'sources.notice.viewIndexed', { index: index + 1 })}
                </Anchor>
              ))}
            </Group>
          </>
        ) : null}
      </Stack>
    </Alert>
  );
}
