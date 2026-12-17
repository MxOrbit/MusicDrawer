import { Alert, Button, Group, Select, Stack, Text, TextInput } from '@mantine/core';
import { useMutation } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import type { RuleConfig, TaskRule } from '../../api/types';
import { isRuleNameValid } from './form';
import { ruleError, useRules, useSaveRule } from './queries';
import { MotionModal as Modal } from '../../app/MotionModal';

interface RuleCopyProps {
  config: RuleConfig;
  dirty: boolean;
  valid: boolean;
  disabled: boolean;
  onLoad: (config?: RuleConfig) => void;
  onLoading: (pending: boolean) => void;
}

export function RuleCopy({ config, dirty, valid, disabled, onLoad, onLoading }: RuleCopyProps) {
  const { t } = useTranslation();
  const api = useApi();
  const rules = useRules();
  const [copy, setCopy] = useState<TaskRule>();
  const [replacement, setReplacement] = useState<string | null>();
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState('');
  const matching = rules.data?.filter((rule) => rule.config.kind === config.kind) ?? [];
  const names = new Set<string>();
  const repeated = new Set<string>();
  for (const { name } of matching) {
    if (names.has(name)) repeated.add(name);
    names.add(name);
  }
  const load = useMutation({
    mutationFn: async (id: string) => {
      const rule = await api.getRule(id);
      if (rule.config.kind !== config.kind) throw new Error('Unexpected rule type');
      return rule;
    },
  });

  function replace(id: string | null) {
    setReplacement(undefined);
    setSaved('');
    if (id === null) {
      load.reset();
      setCopy(undefined);
      onLoad();
      return;
    }
    onLoading(true);
    load.mutate(id, {
      onSuccess(rule) {
        setCopy(rule);
        onLoad(rule.config);
      },
      onError: () => { void rules.refetch(); },
      onSettled: () => onLoading(false),
    });
  }

  function choose(id: string | null) {
    if (dirty) setReplacement(id);
    else replace(id);
  }

  return (
    <Stack gap={4} style={{ overflowWrap: 'anywhere' }}>
      {matching.length > 0 && (
        <Select
          label={t('rules.load')}
          searchable
          nothingFoundMessage={t('rules.emptySearch')}
          disabled={disabled || load.isPending}
          value={null}
          data={matching.map(({ id, name }) => ({
            value: id,
            label: repeated.has(name) ? `${name} · ${id.slice(0, 8)}` : name,
          }))}
          onChange={(id) => { if (id) choose(id); }}
          onKeyDown={(event) => {
            if (event.key === 'Enter') event.preventDefault();
          }}
        />
      )}
      {rules.isError && <Group gap="xs">
        <Text size="sm" c="red">{t('rules.loadFailed')}</Text>
        <Button size="compact-xs" variant="subtle" onClick={() => void rules.refetch()}>{t('rules.reload')}</Button>
      </Group>}
      {load.isError && <Text role="alert" size="sm" c="red">{ruleError(t, load.error)}</Text>}
      <div aria-live="polite">
        {copy && <Text size="xs">{t('rules.copied', { name: copy.name, version: copy.version })}</Text>}
        {saved && <Text size="xs" c="teal">{t('rules.savedCopy', { name: saved })}</Text>}
      </div>
      <Group gap="xs">
        <Button size="compact-xs" variant="subtle" disabled={disabled || load.isPending || !valid} onClick={() => setSaving(true)}>
          {t('rules.saveAs')}
        </Button>
        {copy && <Button size="compact-xs" variant="subtle" color="gray" disabled={disabled || load.isPending}
          onClick={() => choose(null)}>{t('rules.reset')}</Button>}
      </Group>
      {saving && <SaveRuleCopy config={config} onClose={() => setSaving(false)} onSaved={(rule) => {
        setSaving(false);
        setSaved(rule.name);
      }} />}
      <Modal opened={replacement !== undefined} onClose={() => setReplacement(undefined)} title={t('rules.replace')} centered>
        <Group justify="flex-end">
          <Button variant="default" onClick={() => setReplacement(undefined)}>{t('controls.cancel')}</Button>
          <Button onClick={() => replace(replacement ?? null)}>{t('rules.replaceConfirm')}</Button>
        </Group>
      </Modal>
    </Stack>
  );
}

export function SaveRuleCopy({ config, onClose, onSaved, returnFocus = true }: {
  config: RuleConfig;
  onClose: () => void;
  onSaved: (rule: TaskRule) => void;
  returnFocus?: boolean;
}) {
  const { t } = useTranslation();
  const [name, setName] = useState('');
  const save = useSaveRule();
  const trimmed = name.trim();
  const valid = isRuleNameValid(trimmed);
  return (
    <Modal opened onClose={() => { if (!save.isPending) onClose(); }} title={t('rules.saveAs')} centered returnFocus={returnFocus}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: save.isPending }}>
      <form onSubmit={(event) => {
        event.stopPropagation();
        event.preventDefault();
        if (valid && !save.isPending) save.mutate({ name: trimmed, config }, { onSuccess: onSaved });
      }}>
        <Stack gap="sm">
          <Text size="sm">{t('rules.saveHint')}</Text>
          <TextInput data-autofocus label={t('rules.name')} value={name} disabled={save.isPending}
            onChange={(event) => setName(event.currentTarget.value)} error={trimmed && !valid ? t('rules.nameInvalid') : undefined} required />
          {save.isError && <Alert color="red" role="alert">{ruleError(t, save.error)}</Alert>}
          <Group justify="flex-end">
            <Button variant="default" disabled={save.isPending} onClick={onClose}>{t('controls.cancel')}</Button>
            <Button type="submit" disabled={!valid} loading={save.isPending}>{t('rules.save')}</Button>
          </Group>
        </Stack>
      </form>
    </Modal>
  );
}
