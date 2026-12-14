import { expect, test } from '@playwright/test';
import { expectJobCounts, expectReasonCounts, fileRow, inspector, knownJobIds, newJobSince, openJob, openLibrary, openRunPanel, showAllResults, startSelectionAction, submitAction } from './support/console.ts';
import { GROUP_FIXTURE } from './support/fixture.ts';
import { allItems, readFolder, scanFolder } from './support/jobs.ts';
import { text, useLocale } from './support/text.ts';
import { chooseAlbumsFolder, chooseExtraAlbumFolder, labelIsWhole } from './support/ui.ts';

const { source, picks, destination, extraFolder, batchAlbum, picksAlbum } = GROUP_FIXTURE;

test('keeps album and link folders readable in every language on desktop and mobile', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.setViewportSize({ width: 1536, height: 940 });
  await openLibrary(page, source);
  const picker = () => page.getByRole('combobox', { name: text('language.label'), exact: true });
  const languages = await picker().evaluate((select: HTMLSelectElement) => Array.from(select.options, option => option.value));
  expect(languages.length).toBeGreaterThan(0);
  const initialPanel = await openRunPanel(page, 'group_albums');
  await initialPanel.getByRole('radio', { name: text('groupAlbums.releaseModes.link'), exact: true }).check();
  await initialPanel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  try {
    for (const language of languages) {
      await page.setViewportSize({ width: 1536, height: 940 });
      await picker().selectOption(language);
      useLocale(language);
      await expect(page.locator('html')).toHaveAttribute('lang', language);
      const panel = inspector(page);
      for (const width of [1536, 1280, 390, 320]) {
        await test.step(`${language} at ${width}px`, async () => {
          await page.setViewportSize({ width, height: 940 });
          const panelWidth = await panel.evaluate(element => element.clientWidth);
          const policy = panel.getByText(text('albumPlanning.groupPolicy'), { exact: true });
          await expect(policy).toBeVisible();
          expect(await labelIsWhole(policy)).toBe(true);
          for (const key of ['updateCue', 'updateCueHint', 'attachmentPolicy', 'policyHint.best', 'policyHint.keep_all', 'audioPolicy']) {
            expect(await labelIsWhole(panel.getByText(text(`fileOrganization.${key}`), { exact: true })), key).toBe(true);
          }
          for (const field of ['destination', 'additional']) {
            const hint = panel.getByText(text(`groupAlbums.${field}Hint`), { exact: true });
            const path = panel.getByRole('textbox', { name: text(`groupAlbums.${field}`), exact: true });
            await expect(path).toHaveValue(text('directoryPicker.root'));
            expect(await hint.evaluate(element => element.clientWidth)).toBeGreaterThan(panelWidth * 0.75);
            expect(await path.evaluate(element => element.getBoundingClientRect().width)).toBeGreaterThan(panelWidth * 0.45);
          }
          for (const mode of ['first', 'link', 'copy']) {
            await expect(panel.getByRole('radio', { name: text(`groupAlbums.releaseModes.${mode}`), exact: true })).toHaveCount(1);
            for (const key of [`releaseModes.${mode}`, `releaseModeDescriptions.${mode}`]) {
              expect(await labelIsWhole(panel.getByText(text(`groupAlbums.${key}`), { exact: true })), key).toBe(true);
            }
          }
          for (const action of ['chooseDestination', 'chooseAdditional']) {
            const button = panel.getByRole('button', { name: text(`groupAlbums.${action}`), exact: true });
            expect(await labelIsWhole(button), action).toBe(true);
          }
          expect(await panel.locator('form > div').first().evaluate(body => body.scrollWidth <= body.clientWidth + 1)).toBe(true);
        });
      }
    }
  } finally {
    useLocale('en');
  }
});

test('selects a release mode from its radio dot, description or padding, and keeps the extra folder while switching', async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'group_albums');
  const radio = (mode: string) => panel.getByRole('radio', { name: text(`groupAlbums.releaseModes.${mode}`), exact: true });
  for (const mode of ['copy', 'link', 'first']) {
    const description = panel.getByText(text(`groupAlbums.releaseModeDescriptions.${mode}`), { exact: true });
    for (const region of ['description', 'padding']) {
      await radio(mode === 'first' ? 'copy' : 'first').check();
      await description.scrollIntoViewIfNeeded();
      const box = await description.boundingBox();
      if (!box) throw new Error(`Missing ${mode} description`);
      const offset = region === 'description' ? box.height / 2 : box.height + 4;
      await page.mouse.click(box.x + box.width / 2, box.y + offset);
      await expect(radio(mode), `${mode}: ${region}`).toBeChecked();
      if (mode !== 'first') {
        await expect(panel.getByText(text(`groupAlbums.releaseModeNotes.${mode}`), { exact: true })).toBeInViewport({ ratio: 0.99 });
      }
    }
  }

  await radio('link').check();
  await panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  await chooseExtraAlbumFolder(panel, page, extraFolder);
  await expect(page.getByRole('dialog')).toHaveCount(0);
  for (const mode of ['copy', 'first', 'link']) {
    await radio(mode).check();
  }
  await expect(panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true })).toBeChecked();
  await expect(panel.getByRole('textbox', { name: text('groupAlbums.additional'), exact: true })).toHaveValue(`/${extraFolder}`);
});

test('groups every tagged track of a folder into album folders, links them and retags the rest', async ({ page, request }) => {
  await openLibrary(page, source);
  const panel = await openRunPanel(page, 'group_albums');

  const root = text('directoryPicker.root');
  const additional = panel.getByRole('textbox', { name: text('groupAlbums.additional'), exact: true });
  await expect(panel.getByRole('textbox', { name: text('groupAlbums.destination'), exact: true })).toHaveValue(root);
  await expect(panel.getByRole('radio', { name: text('groupAlbums.releaseModes.first'), exact: true })).toBeChecked();
  await expect(panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true })).toHaveCount(0);
  await expect(additional).toHaveCount(0);
  await chooseAlbumsFolder(panel, page, destination);
  await panel.getByRole('radio', { name: text('groupAlbums.releaseModes.link'), exact: true }).check();
  await expect(panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true })).not.toBeChecked();
  await expect(additional).toHaveCount(0);
  await panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  await expect(additional).toHaveValue(root);
  await chooseExtraAlbumFolder(panel, page, extraFolder);
  const before = await knownJobIds(request);
  await submitAction(panel, 'group_albums');
  const groupJobId = await newJobSince(request, before, 'group_albums');

  await expectJobCounts(request, groupJobId, { updated: GROUP_FIXTURE.moved, failed: 0 });
  await expectReasonCounts(request, groupJobId, { missing_tags: GROUP_FIXTURE.missingTags });
  const groupedItems = (await allItems(request, groupJobId)).filter((item) => item.status === 'updated');
  expect(groupedItems.map((item) => item.links).sort()).toEqual([
    [`${extraFolder}/Group A.wav`],
    [`${extraFolder}/Group B.wav`],
  ]);

  await openJob(page, groupJobId);
  await showAllResults(page);
  const movedRow = fileRow(page, 'Group A.wav');
  await expect(movedRow.getByText(`/${destination}/${batchAlbum}`, { exact: true })).toBeVisible();

  const grouped = await readFolder(request, destination);
  expect([...grouped.keys()].sort()).toEqual([
    `${destination}/${batchAlbum}/Group A.wav`,
    `${destination}/${batchAlbum}/Group B.wav`,
  ]);
  expect(grouped.get(`${destination}/${batchAlbum}/Group A.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);
  expect([...(await readFolder(request, source)).keys()]).toEqual([`${source}/g-loose.wav`]);

  await page.getByRole('button', { name: text('tagging.tagMissingCount', { count: GROUP_FIXTURE.missingTags }) }).click();
  await expect(inspector(page).getByText(text('tagging.scopeMissing', { count: GROUP_FIXTURE.missingTags, folder: `/${source}` }))).toBeVisible();
  const beforeTag = await knownJobIds(request);
  await submitAction(inspector(page), 'tag');
  const tagJobId = await newJobSince(request, beforeTag, 'tag');
  expect(tagJobId).not.toBe(groupJobId);
  await expectJobCounts(request, tagJobId, {});
  expect((await allItems(request, tagJobId)).map((item) => item.path)).toEqual([`${source}/g-loose.wav`]);
});

test('groups only the selected files and links them into an extra album folder', async ({ page, request }) => {
  await scanFolder(request, picks);
  await openLibrary(page, picks);
  const panel = await startSelectionAction(page, ['c-a.wav', 'c-b.wav'], text('selection.organize'), text('jobKind.group_albums'));
  await expect(panel.locator('form').getByText(text('actions.scope', { count: 2 }), { exact: true })).toBeVisible();
  await chooseAlbumsFolder(panel, page, destination);
  await panel.getByRole('radio', { name: text('groupAlbums.releaseModes.link'), exact: true }).check();
  await panel.getByRole('checkbox', { name: text('groupAlbums.additionalEnable'), exact: true }).check();
  await chooseExtraAlbumFolder(panel, page, extraFolder);
  const before = await knownJobIds(request);
  await submitAction(panel, 'group_albums');
  const groupJobId = await newJobSince(request, before, 'group_albums');
  await expectJobCounts(request, groupJobId, { updated: 2 });

  expect([...(await readFolder(request, picks)).keys()]).toEqual([`${picks}/c-c.wav`]);
  const grouped = await readFolder(request, destination);
  expect(grouped.has(`${destination}/${picksAlbum}/Choice A.wav`)).toBe(true);
  expect(grouped.get(`${destination}/${picksAlbum}/Choice B.wav`)?.media?.lyrics_bytes ?? 0).toBeGreaterThan(0);

  const items = await allItems(request, groupJobId);
  expect(items.map((item) => item.links).sort()).toEqual([[`${extraFolder}/Choice A.wav`], [`${extraFolder}/Choice B.wav`]]);

  await openJob(page, groupJobId);
  await showAllResults(page);
  await expect(fileRow(page, 'Choice A.wav').getByText(`/${extraFolder}/Choice A.wav`)).toBeVisible();
});
