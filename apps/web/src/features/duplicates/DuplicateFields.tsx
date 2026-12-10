import { Checkbox } from '@mantine/core';
import { useTranslation } from 'react-i18next';

interface DuplicateFieldsProps {
  includeWeak: boolean;
  onChange: (includeWeak: boolean) => void;
}

export function DuplicateFields({ includeWeak, onChange }: DuplicateFieldsProps) {
  const { t } = useTranslation();
  return (
    <Checkbox
      label={t('duplicates.includeWeak')}
      description={t('duplicates.includeWeakDescription')}
      checked={includeWeak}
      onChange={(event) => onChange(event.currentTarget.checked)}
    />
  );
}
