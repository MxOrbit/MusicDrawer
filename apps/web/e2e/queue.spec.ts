import { expect, test } from '@playwright/test';
import { makeJob, makeQueueNode } from '../src/test/fakeApi.ts';
import { text } from './support/text.ts';

for (const layout of ['desktop', 'mobile'] as const) {
  test(`shows and clears a queue dependency on ${layout}`, async ({ page }) => {
    await page.setViewportSize(layout === 'desktop' ? { width: 1440, height: 900 } : { width: 390, height: 844 });
    await page.emulateMedia({ colorScheme: layout === 'desktop' ? 'light' : 'dark' });
    const tag = makeJob({ id: 'tag-wait', kind: 'tag', status: 'running', directory: 'Incoming' });
    const archive = makeJob({ id: 'archive', kind: 'archive_music', status: 'queued', directory: 'Incoming' });
    const scan = makeJob({ id: 'scan', status: 'queued', directory: 'Albums', trigger: 'automatic', origin: {
      source_id: 'albums', plan_id: 'library', plan_name: 'Album index', trigger_id: 'daily', trigger: 'schedule',
      step_id: 'scan', mode: 'whole_directory', ignore: [], excluded_directories: [], grace_seconds: 300,
      schedule: { kind: 'daily', time: '03:00', timezone: 'UTC' },
    } });
    let released = false;
    let requests = 0;

    await page.route(/\/api\/jobs\?/, (route) => route.fulfill({ json: [scan, archive, tag] }));
    await page.route('**/api/jobs/scan', (route) => route.fulfill({ json: { ...scan, status: released ? 'running' : 'queued' } }));
    await page.route('**/api/jobs/scan/items?**', (route) => route.fulfill({ json: [] }));
    await page.route('**/api/jobs/scan/outcomes', (route) => route.fulfill({ json: [] }));
    await page.route('**/api/jobs/scan/events', (route) => route.fulfill({ status: 204 }));
    await page.route('**/api/queue', (route) => {
      requests += 1;
      return route.fulfill({ json: [
        makeQueueNode(tag, { file_waiting: 1 }),
        ...(released ? [] : [makeQueueNode(archive, {
          blockers: [{ id: tag.id, path: 'Incoming/track.lrc', blocking_path: 'Incoming' }],
        })]),
        makeQueueNode(scan, {
          status: released ? 'running' : 'queued',
          blockers: released ? [] : [{ id: archive.id, path: 'Albums', blocking_path: '' }],
        }),
      ] });
    });

    await page.goto('/jobs/scan');
    const main = page.getByRole('main');
    await expect(main.getByText('Album index', { exact: true }).first()).toBeVisible();
    await expect(main.getByRole('link', { name: `${text('jobKind.archive_music')} #archive` })).toBeVisible();
    await expect(main.getByRole('link', { name: `${text('jobKind.tag')} #tag-wait` })).toBeVisible();
    await expect(main.getByRole('link', { name: text('directoryPicker.root') })).toHaveAttribute('href', '/?dir=');
    await expect(main.getByText('/Incoming/track.lrc', { exact: true })).toBeVisible();
    await expect(main.getByRole('link', { name: '/Incoming/track.lrc' })).toHaveCount(0);
    await expect(main.getByText(text('jobControl.fileWait', { count: 1 }))).toBeVisible();
    const chain = await main.getByRole('region', { name: text('queue.waitChain') }).boundingBox();
    expect(chain?.height).toBeLessThan(115);

    if (layout === 'desktop') {
      const queue = page.getByRole('region', { name: text('jobControl.queue') });
      const first = queue.getByRole('link', { name: new RegExp(`${text('jobKind.tag')}.*${text('jobStatus.running')}`) });
      await first.hover();
      await expect(queue.getByRole('link', { name: new RegExp(text('jobKind.scan')) })).toBeInViewport();
      const cancel = queue.getByRole('button', { name: text('queue.cancelJob', { kind: text('jobKind.tag') }) });
      const rowBox = await first.boundingBox();
      const buttonBox = await cancel.boundingBox();
      expect(rowBox && buttonBox && buttonBox.x > rowBox.x + rowBox.width / 2 && buttonBox.y >= rowBox.y).toBe(true);
      await cancel.hover();
      await expect(page.getByRole('tooltip', { name: text('queue.cancelJob', { kind: text('jobKind.tag') }) })).toBeVisible();
    }

    released = true;
    const previous = requests;
    await expect.poll(() => requests).toBeGreaterThan(previous);
    await expect(main.getByRole('region', { name: text('queue.waitChain') })).toHaveCount(0);
    await expect(main.getByText(text('jobStatus.running'), { exact: true })).toBeVisible();
    expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(layout === 'desktop' ? 1440 : 390);
  });
}

test('keeps progress mounted through partial waits and pauses only on the server signal', async ({ page }) => {
  const job = makeJob({ id: 'live-progress', kind: 'tag', status: 'running', directory: 'Inbox' });
  let phase: NonNullable<typeof job.progress> = {
    phase: 'enumerating', completed: 6_682, total: null, paused: false,
  };
  let fileWaiting = 0;
  await page.route(/\/api\/jobs\?/, (route) => route.fulfill({ json: [job] }));
  await page.route('**/api/queue', (route) => route.fulfill({ json: [makeQueueNode(job, {
    progress: phase, file_waiting: fileWaiting,
  })] }));
  await page.goto('/');
  const queue = page.getByRole('region', { name: text('jobControl.queue') });
  const bar = queue.getByRole('progressbar');
  await expect(bar).toBeVisible();
  await expect(bar).not.toHaveAttribute('aria-valuenow', /./);
  await expect(bar).toHaveAttribute('aria-valuetext', /6,682/);
  await bar.evaluate((el) => { el.setAttribute('data-test-observed-progress', 'original'); });

  fileWaiting = 1;
  phase = { phase: 'executing', completed: 1_246, total: 3_280, paused: false };
  await expect(bar).toHaveAttribute('aria-valuenow', '1246');
  await expect(bar).toHaveAttribute('aria-valuemax', '3280');
  await expect(bar).not.toHaveAttribute('data-paused', /./);
  await expect(bar).toHaveAttribute('data-test-observed-progress', 'original');

  phase = { ...phase, paused: true };
  await expect(bar).toHaveAttribute('data-paused', 'true');
  await expect(bar).toHaveAttribute('data-test-observed-progress', 'original');
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await expect.poll(() => bar.evaluate((el) => el.getAnimations({ subtree: true }).length)).toBe(0);
});
