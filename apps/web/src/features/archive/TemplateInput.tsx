import { Button, Checkbox, Group, Stack, TextInput } from '@mantine/core';
import { useRef } from 'react';
import { useTranslation } from 'react-i18next';
import classes from './TemplateInput.module.css';
import type { RememberControl } from './preferences';

function insertField(
  template: string,
  field: string,
  selectionStart: number,
  selectionEnd: number,
): { value: string; caret: number } {
  const token = `{${field}}`;
  return {
    value: template.slice(0, selectionStart) + token + template.slice(selectionEnd),
    caret: selectionStart + token.length,
  };
}

interface TemplateInputProps {
  label: string;
  value: string;
  fields: readonly string[];
  error: string | undefined;
  onChange: (value: string) => void;
  remember?: RememberControl & { label: string };
}

export function TemplateInput({ label, value, fields, error, onChange, remember }: TemplateInputProps) {
  const { t } = useTranslation();
  const input = useRef<HTMLInputElement>(null);

  function insert(field: string) {
    const start = input.current?.selectionStart ?? value.length;
    const end = input.current?.selectionEnd ?? value.length;
    const next = insertField(value, field, start, end);
    onChange(next.value);
    requestAnimationFrame(() => {
      input.current?.focus();
      input.current?.setSelectionRange(next.caret, next.caret);
    });
  }

  return (
    <Stack gap={6}>
      <TextInput
        label={label}
        value={value}
        onChange={(event) => onChange(event.currentTarget.value)}
        error={error}
        disabled={remember?.disabled}
        ref={input}
        classNames={{ input: classes.templateInput }}
        spellCheck={false}
        autoComplete="off"
      />
      <Group gap={4} role="group" aria-label={`${label}: ${t('templates.fieldsLabel')}`}>
        {fields.map((field) => (
          <Button
            key={field}
            type="button"
            variant="default"
            size="compact-xs"
            disabled={remember?.disabled}
            onClick={() => insert(field)}
            aria-label={`${label}: ${t('templates.insertField', { field })}`}
          >
            {`{${field}}`}
          </Button>
        ))}
      </Group>
      {remember === undefined ? null : (
        <Checkbox
          size="sm"
          mt={4}
          label={remember.label}
          checked={remember.checked}
          disabled={remember.disabled}
          onChange={(event) => remember.onChange(event.currentTarget.checked)}
        />
      )}
    </Stack>
  );
}
