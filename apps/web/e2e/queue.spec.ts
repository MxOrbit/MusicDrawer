import { expect, test } from '@playwright/test';
import { makeJob, makeQueueNode } from '../src/test/fakeApi.ts';
import { text } from './support/text.ts';

for (const layout of ['desktop', 'mobile'] as const) {
  test(`shows and clears a queue dependency on ${layout}`, async ({ page }) => {
    await page.setViewportSize(layout === 'desktop' ? { width: 1440, height: 900 } : { width: 390, height: 844 });
    await page.emulateMedia({ colorScheme: layout === 'desktop' ? 'light' : 'dark' });
    const tag = makeJob({ id: 'tag-wait', kind: 'tag', state: 'running', directory: 'Incoming' });
    const archive = makeJob({ id: 'archive', kind: 'archive_music', state: 'queued', directory: 'Incoming' });
    const scan = makeJob({ id: 'scan', state: 'queued', directory: 'Albums', trigger: 'automatic', origin: {
      source_id: 'albums', plan_id: 'library', plan_name: 'Album index', trigger_id: 'daily', trigger: 'schedule',
      step_id: 'scan', mode: 'whole_directory', ignore: [], excluded_directories: [], grace_seconds: 300,
      schedule: { kind: 'daily', time: '03:00', timezone: 'UTC' },
    } });
    let released = false;
    let requests = 0;

    await page.route(/\/api\/jobs\?/, (route) => route.fulfill({ json: [scan, archive, tag] }));
    await page.route('**/api/jobs/scan', (route) => route.fulfill({ json: { ...scan, state: released ? 'running' : 'queued' } }));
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
          state: released ? 'running' : 'queued',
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
      const first = queue.getByRole('link', {
        name: `${text('jobKind.tag')} ${text('trigger.manual')} Incoming`,
        exact: true,
      });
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

test('keeps stages mounted as partial waits become a full wait', async ({ page }) => {
  const job = makeJob({ id: 'live-progress', kind: 'tag', state: 'running', directory: 'Inbox' });
  const enumeration = {
    phase: 'enumerating', completed: 6_682, total: null, state: 'active', elapsed_ms: 4_000, units_per_second: null,
  } as const;
  const execution = {
    phase: 'executing', completed: 1_246, total: 3_280, state: 'waiting', elapsed_ms: 60_000, units_per_second: 20.77,
  } as const;
  let snapshot: typeof job = {
    ...job,
    stages: [enumeration],
  };
  let fileWaiting = 0;
  await page.route(/\/api\/jobs\?/, (route) => route.fulfill({ json: [snapshot] }));
  await page.route('**/api/queue', (route) => route.fulfill({ json: [makeQueueNode(snapshot, { file_waiting: fileWaiting })] }));
  await page.goto('/');
  const queue = page.getByRole('region', { name: text('jobControl.queue') });
  const unknown = queue.getByRole('progressbar', { name: text('runProgress.phase.enumerating') });
  const known = queue.getByRole('progressbar', { name: text('runProgress.phase.executing') });
  await expect(unknown).toBeVisible();
  await expect(unknown).not.toHaveAttribute('aria-valuenow', /./);
  await expect(unknown).toHaveAttribute('aria-valuetext', /6,682/);
  await unknown.evaluate((el) => { el.setAttribute('data-test-observed-progress', 'original'); });
  const trackHeight = await unknown.evaluate((el) => el.getBoundingClientRect().height);

  fileWaiting = 1;
  snapshot = { ...snapshot, stages: [execution, enumeration] };
  await expect(known).toHaveAttribute('aria-valuenow', '1246');
  await expect(known).toHaveAttribute('aria-valuemax', '3280');
  await expect(known.locator('..')).toHaveAttribute('data-state', 'waiting');
  const fill = known.locator('> *');
  await expect(fill).toBeVisible();
  const fillRatio = await fill.evaluate((el) => el.getBoundingClientRect().width / el.parentElement!.getBoundingClientRect().width);
  expect(fillRatio).toBeCloseTo(execution.completed / execution.total, 3);
  await expect(known.locator('..')).toContainText(text('runProgress.elapsed', { time: '01:00' }));
  await expect(known.locator('..')).not.toContainText(text('runProgress.rate', { rate: 20.77 }));
  await expect(unknown.locator('..')).toHaveAttribute('data-state', 'active');
  await expect(unknown).toHaveAttribute('data-test-observed-progress', 'original');

  snapshot = {
    ...snapshot, state: 'waiting', stages: [execution, { ...enumeration, state: 'waiting' }],
    wait: { reason: 'unavailable', detail: 'Waiting for available disk space', next_at: Date.now() + 60_000 },
  };
  await expect(unknown.locator('..')).toHaveAttribute('data-state', 'waiting');
  await expect(unknown).toHaveAttribute('data-test-observed-progress', 'original');
  await expect(unknown.locator('> *')).toHaveCount(0);
  expect(await unknown.evaluate((el) => el.getBoundingClientRect().height)).toBe(trackHeight);
  await expect(queue.getByText(text('runWait.reason.unavailable'), { exact: false })).toContainText('Waiting for available disk space');
  await expect(queue.getByRole('button', { name: text('queue.cancelJob', { kind: text('jobKind.tag') }) })).toBeAttached();
  snapshot = { ...snapshot, state: 'running', wait: null, stages: [execution, enumeration] };
  await expect(unknown.locator('..')).toHaveAttribute('data-state', 'active');
  await expect(unknown.locator('> *')).toHaveCount(1);
  expect(await unknown.evaluate((el) => el.getBoundingClientRect().height)).toBe(trackHeight);
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await expect.poll(() => unknown.evaluate((el) => el.getAnimations({ subtree: true }).length)).toBe(0);
});
