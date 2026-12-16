import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, expect, it, vi } from 'vitest';
import { ApiError } from '../../api/errors';
import type { TaskRule } from '../../api/types';
import { Providers } from '../../app/Providers';
import { appI18n } from '../../i18n';
import { createFakeApi } from '../../test/fakeApi';
import { AutomationPage } from '../pages/AutomationPage';
import { defaultTaggingOptions } from '../tagging/options';
import { ruleError } from './queries';

const t = appI18n.t;
const cleanup: TaskRule = {
  id: 'cleanup', version: 1, name: 'Maintenance', config: { kind: 'cleanup_scan', cleanup_scan: { categories: ['empty_directory'] } },
};

beforeEach(async () => {
  await appI18n.changeLanguage('en');
  window.history.replaceState({}, '', '/automation?tab=rules');
});

it('creates an archive rule with the same name and saves the business settings without a run scope', async () => {
  const { api } = createFakeApi({ jobs: [], items: {}, rules: [cleanup] });
  const create = vi.spyOn(api, 'createRule');
  const user = userEvent.setup();
  render(<Providers api={api}><AutomationPage /></Providers>);

  const trigger = screen.getByRole('button', { name: t('rules.create') });
  await user.click(trigger);
  const dialog = within(await screen.findByRole('dialog', { name: t('rules.create') }));
  await user.type(dialog.getByRole('textbox', { name: t('rules.name') }), cleanup.name);
  await user.selectOptions(dialog.getByRole('combobox', { name: t('rules.kind') }), 'archive_music');
  expect(dialog.queryByText(t('musicArchive.scopeLabel'))).not.toBeInTheDocument();
  expect(dialog.queryByText(t('newJob.sourceDirectory'))).not.toBeInTheDocument();
  expect(dialog.queryByText(t('archiveAlbums.rememberSources'))).not.toBeInTheDocument();
  expect(dialog.getByRole('note')).toHaveTextContent(t('automaticDecision.attachments'));
  const save = dialog.getByRole('button', { name: t('rules.save') });
  await waitFor(() => expect(save).toBeEnabled());
  await user.click(save);

  await screen.findByText(t('rules.saved'));
  expect(await screen.findAllByText(cleanup.name, { exact: true })).toHaveLength(2);
  expect(create).toHaveBeenCalledOnce();
  const [body] = create.mock.calls[0]!;
  expect(body).toMatchObject({ name: cleanup.name, config: { kind: 'archive_music', archive_music: { update_cue: true } } });
  expect(body).not.toHaveProperty('config.archive_music.mode');
  expect(body).not.toHaveProperty('config.archive_music.include_target_extras');
  expect(trigger).toHaveFocus();
});

it('keeps the draft through save and reload failures and replaces it only on successful conflict reload', async () => {
  const { api } = createFakeApi({ jobs: [], items: {}, rules: [cleanup] });
  const saveFailure = new Error('Temporary write failure');
  const reloadFailure = new Error('Temporary read failure');
  const update = vi.spyOn(api, 'updateRule').mockRejectedValueOnce(saveFailure);
  const reload = vi.spyOn(api, 'getRule').mockRejectedValueOnce(reloadFailure);
  const user = userEvent.setup();
  render(<Providers api={api}><AutomationPage /></Providers>);

  await user.click(await screen.findByRole('button', { name: t('rules.edit') }));
  const dialog = within(await screen.findByRole('dialog', { name: t('rules.edit') }));
  const name = dialog.getByRole('textbox', { name: t('rules.name') });
  const save = dialog.getByRole('button', { name: t('rules.save') });
  await user.clear(name);
  await user.type(name, 'My unsaved changes');
  await user.click(save);
  await dialog.findByText(ruleError(t, saveFailure));
  expect(name).toHaveValue('My unsaved changes');

  await api.updateRule(cleanup.id, { name: 'Edited elsewhere', version: cleanup.version, config: cleanup.config });
  await user.click(save);
  const reloadButton = await dialog.findByRole('button', { name: t('rules.reload') });
  expect(name).toHaveValue('My unsaved changes');
  expect(save).toBeDisabled();
  expect(reload).not.toHaveBeenCalled();

  await user.click(reloadButton);
  await dialog.findByText(ruleError(t, reloadFailure));
  expect(name).toHaveValue('My unsaved changes');
  await user.click(reloadButton);
  const current = await screen.findByDisplayValue('Edited elsewhere');
  expect(current).toHaveFocus();
  const updatedDialog = within(screen.getByRole('dialog', { name: t('rules.edit') }));
  expect(updatedDialog.getByText(t('rules.version', { version: 2 }))).toBeVisible();
  await user.click(updatedDialog.getByRole('button', { name: t('rules.save') }));
  await screen.findByText(t('rules.saved'));
  expect(update).toHaveBeenLastCalledWith(cleanup.id, expect.objectContaining({ version: 2, name: 'Edited elsewhere' }));
});

it('loads the actual plan references when deletion is blocked after confirmation', async () => {
  const tag: TaskRule = { id: 'tag', name: 'Tagging', version: 1, config: { kind: 'tag', tagging: defaultTaggingOptions() } };
  const { api } = createFakeApi({ jobs: [], items: {}, rules: [tag] });
  const inUse = new ApiError(409, 'rule_in_use', 'Rule in use');
  const remove = vi.spyOn(api, 'deleteRule').mockRejectedValueOnce(inUse);
  const references = [{ directory: 'Incoming', plan_id: 'nightly', step_id: 'tag-step' }];
  vi.spyOn(api, 'getRuleReferences').mockResolvedValueOnce([]).mockResolvedValue(references);
  const user = userEvent.setup();
  render(<Providers api={api}><AutomationPage /></Providers>);

  const trigger = await screen.findByRole('button', { name: t('rules.delete') });
  await user.click(trigger);
  const dialog = within(await screen.findByRole('dialog', { name: t('rules.delete') }));
  expect(dialog.getByText(t('rules.deleteConfirm', { name: tag.name }))).toBeVisible();
  await dialog.findByText(t('rules.noReferences'));
  expect(remove).not.toHaveBeenCalled();
  const confirm = dialog.getByRole('button', { name: t('rules.delete') });
  await user.click(confirm);

  expect(await dialog.findByText(ruleError(t, inUse))).toBeVisible();
  expect(await dialog.findByText('/Incoming')).toBeVisible();
  const location = dialog.getByText(t('rules.referenceLocation', { plan: 'nightly', step: 'tag-step' }));
  expect(location.closest('a')).toBeNull();
  expect(confirm).toBeDisabled();
  expect(remove).toHaveBeenCalledWith(tag.id, tag.version);
  await user.keyboard('{Escape}');
  await waitFor(() => expect(trigger).toHaveFocus());
});
