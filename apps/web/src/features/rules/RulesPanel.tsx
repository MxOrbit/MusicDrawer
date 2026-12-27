import { Alert, Button, Group, Loader, Stack, Text, Title } from '@mantine/core';
import { useMediaQuery } from '@mantine/hooks';
import { useMutation } from '@tanstack/react-query';
import { AnimatePresence } from 'motion/react';
import { useLayoutEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useApi } from '../../api/ApiProvider';
import { ApiError } from '../../api/errors';
import type { TaskRule } from '../../api/types';
import { MotionListItem } from '../../app/MotionListItem';
import { useFormatters } from '../../i18n/format';
import { AffectedRunsNotice, type AutomationNotice } from '../sources/AffectedRunsNotice';
import { useDeleteRule, useRuleReferences, useRules } from './queries';
import { RuleEditor } from './RuleEditor';
import { isStaleRuleError, RuleEditorError, type RuleReload } from './RuleEditorError';
import { RuleReferences } from './RulesPanelReferences';
import { RuleSummary } from './RuleSummary';
import classes from './RulesPanel.module.css';
import { MotionModal as Modal } from '../../app/MotionModal';

type Dialog = { action: 'create' } | { action: 'edit' | 'delete'; rule: TaskRule };

export function RulesPanel() {
  const { t } = useTranslation();
  const format = useFormatters();
  const api = useApi();
  const rules = useRules();
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [notice, setNotice] = useState<AutomationNotice | null>(null);
  const createButton = useRef<HTMLButtonElement>(null);
  const dialogTrigger = useRef<HTMLButtonElement>(null);
  const reload = useMutation({
    mutationFn: (id: string) => api.getRule(id),
    onSuccess: (rule) => {
      setDialog((current) => current && current.action !== 'create' && current.rule.id === rule.id ? { ...current, rule } : current);
      void rules.refetch();
    },
  });

  useLayoutEffect(() => {
    if (dialog !== null || dialogTrigger.current === null) return;
    const previous = dialogTrigger.current;
    const trigger = previous.isConnected && !previous.closest(`.${classes.row}[inert]`) ? previous : createButton.current;
    dialogTrigger.current = null;
    trigger?.focus({ preventScroll: true });
  }, [dialog]);

  function open(next: Dialog, trigger: HTMLButtonElement) {
    dialogTrigger.current = trigger;
    reload.reset();
    setNotice(null);
    setDialog(next);
  }

  function finish(result: 'saved' | 'deleted', affectedRuns: string[]) {
    if (result === 'deleted') dialogTrigger.current = createButton.current;
    setNotice({ message: `rules.${result}`, affectedRuns });
    setDialog(null);
  }

  const original = dialog && dialog.action !== 'create' ? dialog.rule : undefined;
  const versionKey = original ? `${original.id}/${original.version}` : 'new';
  const ruleOrder = JSON.stringify(rules.data?.map(({ id }) => id) ?? []);

  return (
    <Stack className={classes.panel} gap="md">
      <Group justify="space-between" align="center">
        <Title order={2} size="h4">{t('rules.title')}</Title>
        <Button ref={createButton} aria-haspopup="dialog" onClick={(event) => open({ action: 'create' }, event.currentTarget)}>
          {t('rules.create')}
        </Button>
      </Group>
      {notice ? <AffectedRunsNotice notice={notice} onClose={() => setNotice(null)} /> : null}
      {rules.isPending ? <Group justify="center"><Loader size="sm" role="status" aria-label={t('rules.title')} /></Group> : null}
      {rules.isError ? (
        <Alert color="red" role="alert">
          <Group justify="space-between" gap="xs">
            <Text size="sm">{t('rules.loadFailed')}</Text>
            <Button size="compact-sm" variant="default" loading={rules.isFetching} onClick={() => void rules.refetch()}>
              {t('sources.retry')}
            </Button>
          </Group>
        </Alert>
      ) : null}
      {rules.isSuccess && rules.data.length === 0 ? (
        <Stack gap="xs">
          <Text size="sm">{t('automationSetup.reuse', { folders: t('rules.directories'), plan: t('plans.add') })}</Text>
          <Text size="sm" c="var(--md-ink-muted)">{t('automationSetup.manual', { save: t('rules.saveAs') })}</Text>
        </Stack>
      ) : null}
      <ul className={classes.list} role="list" aria-label={t('rules.title')}>
        <AnimatePresence initial={false} mode="popLayout">
          {rules.data?.map((rule) => (
            <MotionListItem className={classes.row} key={rule.id} layoutDependency={ruleOrder}>
              <Stack className={classes.identity} gap={2} id={`rule-${rule.id}`}>
                <Text fw={600}><bdi>{rule.name}</bdi></Text>
                <Text size="xs" c="var(--md-ink-muted)">{t(`jobKind.${rule.config.kind}`)} · {t('rules.version', { version: format.number(rule.version) })}</Text>
              </Stack>
              <RuleSummary config={rule.config} />
              <Group className={classes.actions} gap="xs">
                <Button size="compact-sm" variant="default" aria-haspopup="dialog" aria-describedby={`rule-${rule.id}`}
                  onClick={(event) => open({ action: 'edit', rule }, event.currentTarget)}>
                  {t('rules.edit')}
                </Button>
                <Button size="compact-sm" variant="subtle" color="red" aria-haspopup="dialog" aria-describedby={`rule-${rule.id}`}
                  onClick={(event) => open({ action: 'delete', rule }, event.currentTarget)}>
                  {t('rules.delete')}
                </Button>
              </Group>
            </MotionListItem>
          ))}
        </AnimatePresence>
      </ul>
      {dialog?.action === 'delete' ? (
        <DeleteRuleDialog key={versionKey} rule={dialog.rule} reload={reload} onClose={() => setDialog(null)} onDeleted={(runs) => finish('deleted', runs)} />
      ) : dialog ? (
        <RuleEditor key={versionKey} original={original} reload={reload} onClose={() => setDialog(null)} onSaved={(runs) => finish('saved', runs)} />
      ) : null}
    </Stack>
  );
}

function DeleteRuleDialog({ rule, reload, onClose, onDeleted }: {
  rule: TaskRule;
  reload: RuleReload;
  onClose: () => void;
  onDeleted: (affectedRuns: string[]) => void;
}) {
  const { t } = useTranslation();
  const format = useFormatters();
  const fullScreen = useMediaQuery('(width < 48em)', false, { getInitialValueInEffect: false });
  const references = useRuleReferences(rule.id);
  const remove = useDeleteRule();
  const busy = remove.isPending || reload.isPending;
  const inUse = references.isSuccess && references.data.length > 0;
  const wasInUse = remove.error instanceof ApiError && remove.error.code === 'rule_in_use';
  const blocked = busy || inUse || isStaleRuleError(remove.error);

  function confirm() {
    if (blocked) return;
    remove.mutate(rule, {
      onSuccess: ({ affected_runs }) => onDeleted(affected_runs),
      onError: (error) => {
        if (error instanceof ApiError && error.code === 'rule_in_use') void references.refetch({ cancelRefetch: false });
      },
    });
  }

  return (
    <Modal opened onClose={onClose} centered fullScreen={fullScreen} size="lg" returnFocus={false}
      title={t('rules.delete')} closeButtonProps={{ 'aria-label': t('controls.closeDialog'), disabled: busy }}
      closeOnEscape={!busy} closeOnClickOutside={!busy}>
      <Stack gap="md">
        <div className={classes.deletePrompt}>
          <Text>{t('rules.deleteConfirm', { name: rule.name })}</Text>
          <Text size="xs" c="var(--md-ink-muted)">{t(`jobKind.${rule.config.kind}`)} · {t('rules.version', { version: format.number(rule.version) })}</Text>
        </div>
        {inUse && !wasInUse ? <Alert color="yellow" role="alert">{t('rules.inUse')}</Alert> : null}
        <RuleReferences query={references} onNavigate={onClose} />
        {remove.error ? <RuleEditorError error={remove.error} reload={reload} original={rule} /> : null}
        <Group justify="flex-end" gap="xs">
          <Button variant="default" data-autofocus disabled={busy} onClick={onClose}>{t('controls.cancel')}</Button>
          <Button color="red" disabled={blocked} loading={remove.isPending} onClick={confirm}>{t('rules.delete')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
