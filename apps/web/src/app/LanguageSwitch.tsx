import { NativeSelect } from '@mantine/core';
import { IconLanguage } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { isLanguage, languageNames, setLanguage } from '../i18n';

export function LanguageSwitch() {
  const { t, i18n } = useTranslation();

  return (
    <NativeSelect
      size="xs"
      aria-label={t('language.label')}
      leftSection={<IconLanguage size={16} aria-hidden />}
      value={i18n.resolvedLanguage}
      onChange={({ currentTarget: { value } }) => {
        if (isLanguage(value)) setLanguage(value);
      }}
    >
      {Object.entries(languageNames).map(([code, name]) => (
        <option key={code} value={code} lang={code}>{name}</option>
      ))}
    </NativeSelect>
  );
}
