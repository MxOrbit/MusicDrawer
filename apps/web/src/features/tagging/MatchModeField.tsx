import { Checkbox, SegmentedControl, Stack, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { MatchMode } from '../../api/types';
import type { RememberControl } from '../archive/preferences';
import { MATCH_MODES } from './options';

interface MatchModeFieldProps {
  value: MatchMode;
  onChange: (mode: MatchMode) => void;
  context: 'tagging' | 'archiveAlbums';
  remember?: RememberControl;
}

export function MatchModeField({ value, onChange, context, remember }: MatchModeFieldProps) {
  const { t } = useTranslation();
  const labelId = useId();
  const descriptionId = useId();

  return (
    <Stack gap={6}>
      <Text size="sm" fw={500} id={labelId}>{t('tagging.matchMode')}</Text>
      <SegmentedControl<MatchMode>
        fullWidth
        aria-labelledby={labelId}
        aria-describedby={descriptionId}
        value={value}
        onChange={onChange}
        data={MATCH_MODES.map((mode) => ({ value: mode, label: t(`tagging.matchModes.${mode}`) }))}
      />
      <Stack id={descriptionId} gap={4}>
        <Text size="xs" c="dimmed">{t(`${context}.matchModeDescription.${value}`)}</Text>
        <Text size="xs" c="dimmed">{t('tagging.matchingPolicy')}</Text>
      </Stack>
      {remember && (
        <Checkbox
          size="sm"
          label={t('rules.rememberMode')}
          checked={remember.checked}
          disabled={remember.disabled}
          onChange={(event) => remember.onChange(event.currentTarget.checked)}
        />
      )}
    </Stack>
  );
}
