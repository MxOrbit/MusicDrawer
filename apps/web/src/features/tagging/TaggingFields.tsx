import { Checkbox, SegmentedControl, Stack, Text } from '@mantine/core';
import { useId } from 'react';
import { useTranslation } from 'react-i18next';
import type { MatchMode, TaggingOptions } from '../../api/types';
import { MATCH_MODES } from './options';

interface TaggingFieldsProps {
  value: TaggingOptions;
  onChange: (value: TaggingOptions) => void;
}

export function TaggingFields({ value, onChange }: TaggingFieldsProps) {
  const { t } = useTranslation();
  const labelId = useId();

  return (
    <Stack gap="sm">
      <Stack gap={6}>
        <Text size="sm" fw={500} id={labelId}>
          {t('tagging.matchMode')}
        </Text>
        <SegmentedControl
          fullWidth
          aria-labelledby={labelId}
          value={value.match_mode}
          onChange={(mode) => onChange({ ...value, match_mode: mode as MatchMode })}
          data={MATCH_MODES.map((mode) => ({ value: mode, label: t(`tagging.matchModes.${mode}`) }))}
        />
        <Text size="xs" c="dimmed">
          {t(`tagging.matchModeDescription.${value.match_mode}`)}
        </Text>
      </Stack>
      <Checkbox
        label={t('tagging.overwrite')}
        description={t('tagging.overwriteDescription')}
        checked={value.overwrite}
        onChange={(event) => onChange({ ...value, overwrite: event.currentTarget.checked })}
      />
    </Stack>
  );
}
