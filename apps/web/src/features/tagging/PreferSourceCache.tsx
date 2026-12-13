import { Checkbox } from '@mantine/core';
import { useTranslation } from 'react-i18next';

export function PreferSourceCache({ checked, onChange }: { checked: boolean; onChange: (checked: boolean) => void }) {
  const { t } = useTranslation();
  return (
    <Checkbox
      label={t('sourceCache.prefer')}
      description={t('sourceCache.description')}
      checked={checked}
      onChange={(event) => onChange(event.currentTarget.checked)}
    />
  );
}
