import { Badge, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { SourceActionKind } from '../../api/types';

interface RuleStatusProps {
  kind?: SourceActionKind;
  enabled: boolean;
  scheduleCount: number;
  watch?: boolean;
  onDiscovery?: boolean;
}

export function RuleStatus({ kind, enabled, scheduleCount, watch, onDiscovery }: RuleStatusProps) {
  const { t } = useTranslation();
  if (!enabled) return <Badge color="gray" variant="outline">{t('folderAutomation.disabled')}</Badge>;
  return (
    <>
      <Badge color={scheduleCount > 0 ? 'green' : 'gray'} variant="light">
        {scheduleCount > 0 ? t('folderAutomation.scheduleCount', { count: scheduleCount }) : t('sources.scheduleNone')}
      </Badge>
      {watch !== undefined ? (
        <Text component="span" size="xs">{t(watch ? 'sources.watchOn' : 'sources.watchOff')}</Text>
      ) : null}
      {onDiscovery ? (
        <Text component="span" size="xs">
          {t(kind === 'tag' ? 'folderAutomation.tagOnDiscovery' : 'folderAutomation.organizeOnDiscovery')}
        </Text>
      ) : null}
    </>
  );
}
