import { Button, Group, Stack, Text, TextInput } from '@mantine/core';
import { useRef } from 'react';
import { useTranslation } from 'react-i18next';
import type { RenameOptions } from '../../api/types';
import { UpdateCueField } from './CompanionFields';
import classes from './TemplateFields.module.css';
import { insertField, TEMPLATE_FIELDS, validateTemplate, type TemplateError, type TemplateField } from './templates';

type TemplateKey = 'album_template' | 'loose_template';

interface TemplateFieldsProps {
  value: RenameOptions;
  onChange: (value: RenameOptions) => void;
  showErrors: boolean;
}

export function getTemplateErrors(value: RenameOptions): Record<TemplateKey, TemplateError | null> {
  return {
    album_template: validateTemplate(value.album_template),
    loose_template: validateTemplate(value.loose_template),
  };
}

export function TemplateFields({ value, onChange, showErrors }: TemplateFieldsProps) {
  const { t } = useTranslation();
  const inputs = useRef<Record<TemplateKey, HTMLInputElement | null>>({
    album_template: null,
    loose_template: null,
  });
  const errors = getTemplateErrors(value);

  function describe(error: TemplateError | null): string | undefined {
    if (!showErrors || error === null) {
      return undefined;
    }
    return t(`templates.errors.${error.code}`, { field: 'field' in error ? error.field : '' });
  }

  function insert(key: TemplateKey, field: TemplateField) {
    const input = inputs.current[key];
    const start = input?.selectionStart ?? value[key].length;
    const end = input?.selectionEnd ?? value[key].length;
    const next = insertField(value[key], field, start, end);
    onChange({ ...value, [key]: next.value });
    requestAnimationFrame(() => {
      input?.focus();
      input?.setSelectionRange(next.caret, next.caret);
    });
  }

  function renderField(key: TemplateKey, label: string) {
    return (
      <Stack gap={6} key={key}>
        <TextInput
          label={label}
          value={value[key]}
          onChange={(event) => onChange({ ...value, [key]: event.currentTarget.value })}
          error={describe(errors[key])}
          ref={(element) => {
            inputs.current[key] = element;
          }}
          classNames={{ input: classes.templateInput }}
          spellCheck={false}
          autoComplete="off"
        />
        <Group gap={4} role="group" aria-label={t('templates.fieldsLabel')}>
          {TEMPLATE_FIELDS.map((field) => (
            <Button
              key={field}
              type="button"
              variant="default"
              size="compact-xs"
              onClick={() => insert(key, field)}
              aria-label={`${label}: ${t('templates.insertField', { field })}`}
            >
              {`{${field}}`}
            </Button>
          ))}
        </Group>
      </Stack>
    );
  }

  return (
    <Stack gap="sm">
      <Text size="sm" c="dimmed">
        {t('templates.hint')}
      </Text>
      <Text size="sm" c="dimmed">
        {t('templates.example')}
      </Text>
      {renderField('album_template', t('templates.album'))}
      {renderField('loose_template', t('templates.loose'))}
      <UpdateCueField value={value.update_cue} onChange={(update_cue) => onChange({ ...value, update_cue })} />
    </Stack>
  );
}
