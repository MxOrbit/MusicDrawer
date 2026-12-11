import { act, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useSearchParams } from 'react-router';
import { App } from '../../app/App';
import { Providers } from '../../app/Providers';
import { createFakeApi } from '../../test/fakeApi';
import { CONSOLE_VIEW, ViewStore, ViewStoreContext } from '../console/viewStore';
import { FolderTree, libraryHref } from './FolderTree';
import { ShellProvider } from './ShellContext';

const rowRenders = vi.hoisted(() => [] as string[]);

vi.mock('react-router', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-router')>();
  return {
    ...actual,
    // A folder row renders one link that carries its path, so the renders of these links count the renders of rows.
    Link: (props: React.ComponentProps<typeof actual.Link>) => {
      const path: unknown = Reflect.get(props, 'data-path');
      if (typeof path === 'string') rowRenders.push(path);
      return <actual.Link {...props} />;
    },
  };
});

const folder = (index: number) => `f${String(index).padStart(4, '0')}`;
const FOLDERS = 4_695;

const library: Record<string, string[]> = {
  '': Array.from({ length: FOLDERS }, (_, index) => folder(index)),
  f0000: ['f0000/a', 'f0000/b'],
  f4000: ['f4000/inner'],
  'f4000/inner': [],
  f0001: ['f0001/constructor', 'f0001/__proto__', 'f0001/toString'],
};

function TreeHost({ onNavigate }: { onNavigate: () => void }) {
  const [params] = useSearchParams();
  return <FolderTree current={params.get('dir') ?? ''} onNavigate={onNavigate} />;
}

function renderTree(directory = '') {
  window.history.replaceState(null, '', libraryHref(directory));
  const fake = createFakeApi({ jobs: [], items: {}, directories: library });
  const onNavigate = vi.fn();
  render(
    <Providers api={fake.api}>
      <ShellProvider onJobStarted={() => undefined}>
        <TreeHost onNavigate={onNavigate} />
      </ShellProvider>
    </Providers>,
  );
  return { ...fake, onNavigate };
}

const link = (name: string) => screen.findByRole('link', { name });
const treeItem = async (name: string) => (await link(name)).closest('[role="treeitem"]') as HTMLElement;
const tabStops = () => within(screen.getByRole('tree')).queryAllByRole('link').concat(within(screen.getByRole('tree')).queryAllByRole('button')).filter((element) => element.tabIndex >= 0);

/** Without layout the button of a menu counts as clipped by the scroll container, and the menu stays hidden. */
function mockLayout() {
  vi.spyOn(window.HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function rect(this: HTMLElement) {
    const [left, top, width, height] = this.classList.contains('scroll') ? [0, 0, 240, 480] : [10, 10, 20, 20];
    return { left, top, width, height, right: left + width, bottom: top + height, x: left, y: top, toJSON: () => ({}) };
  });
}

const scrollHeightDescriptor = Object.getOwnPropertyDescriptor(window.HTMLElement.prototype, 'scrollHeight');
const scrollToDescriptor = Object.getOwnPropertyDescriptor(window.HTMLElement.prototype, 'scrollTo');

/** jsdom does not scroll. This lets the scroll container of the tree scroll like a browser, and only it, so other widgets stay untouched. */
function enableScrolling() {
  Object.defineProperty(window.HTMLElement.prototype, 'scrollHeight', {
    configurable: true,
    get(this: HTMLElement) {
      return Number.parseFloat((this.firstElementChild as HTMLElement | null)?.style.height ?? '') || 0;
    },
  });
  window.HTMLElement.prototype.scrollTo = function scroll(this: HTMLElement, options: ScrollToOptions) {
    scrollTo(options);
    this.scrollTop = options.top ?? 0;
    act(() => {
      this.dispatchEvent(new Event('scroll'));
    });
  } as typeof window.HTMLElement.prototype.scrollTo;
}

const scrollTo = vi.fn();

beforeEach(() => {
  window.localStorage.clear();
  rowRenders.length = 0;
  scrollTo.mockClear();
});

afterEach(() => {
  vi.restoreAllMocks();
  for (const [property, descriptor] of [['scrollHeight', scrollHeightDescriptor], ['scrollTo', scrollToDescriptor]] as const) {
    if (descriptor === undefined) delete (window.HTMLElement.prototype as unknown as Record<string, unknown>)[property];
    else Object.defineProperty(window.HTMLElement.prototype, property, descriptor);
  }
});

describe('folder tree', () => {
  it('renders only the rows in view of a folder with thousands of subfolders', async () => {
    renderTree();
    await link(folder(0));

    const items = screen.getAllByRole('treeitem');
    expect(items.length).toBeLessThanOrEqual(60);
    expect(items[0]).toHaveAttribute('aria-level', '1');
    expect(items[1]).toHaveAttribute('aria-level', '2');
    expect(items[1]).toHaveAttribute('aria-setsize', String(FOLDERS));
    expect(items[1]).toHaveAttribute('aria-posinset', '1');
    expect(screen.getByRole('tree', { name: 'Music folders' })).toBeInTheDocument();
  });

  it('opens the folders above a deep link and scrolls to its folder', async () => {
      enableScrolling();
    renderTree('f4000/inner');

    const inner = await treeItem('inner');
    expect(inner).toHaveAttribute('aria-selected', 'true');
    expect(inner).toHaveAttribute('aria-level', '3');
    expect(await treeItem('f4000')).toHaveAttribute('aria-expanded', 'true');
    expect(inner).toHaveAttribute('aria-expanded', 'false');
    expect(screen.getAllByRole('treeitem').length).toBeLessThanOrEqual(60);
    await waitFor(() => expect(scrollTo).toHaveBeenCalledWith(expect.objectContaining({ top: expect.any(Number) })));
    expect(scrollTo.mock.calls.some(([options]) => options.top > 0)).toBe(true);
  });

  describe('keyboard', () => {
    it('has one Tab stop, the row of the current folder, plus its menu', async () => {
      const user = userEvent.setup();
      renderTree('f4000/inner');
      await link('inner');

      expect(tabStops().map((element) => element.getAttribute('aria-label') ?? element.textContent)).toEqual(['inner', 'Actions for inner']);
      await user.tab();
      expect(await link('inner')).toHaveFocus();
    });

    it('moves between rows with the arrow keys and does not navigate', async () => {
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      const address = window.location.search;

      await user.tab();
      expect(await link('Music root')).toHaveFocus();
      await user.keyboard('{ArrowDown}');
      expect(await link(folder(0))).toHaveFocus();
      expect(tabStops().map((element) => element.getAttribute('aria-label') ?? element.textContent)).toEqual([folder(0), `Actions for ${folder(0)}`]);
      await user.keyboard('{ArrowDown}');
      expect(await link(folder(1))).toHaveFocus();
      await user.keyboard('{ArrowUp}');
      expect(await link(folder(0))).toHaveFocus();
      expect(window.location.search).toBe(address);
    });

    it('focuses rows that were not rendered with Home and End', async () => {
      enableScrolling();
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      await user.tab();

      await user.keyboard('{End}');
      await waitFor(() => expect(screen.getByRole('link', { name: folder(FOLDERS - 1) })).toHaveFocus());
      expect(screen.getAllByRole('treeitem').length).toBeLessThanOrEqual(60);
      expect(screen.queryByRole('link', { name: folder(0) })).not.toBeInTheDocument();

      await user.keyboard('{Home}');
      await waitFor(() => expect(screen.getByRole('link', { name: 'Music root' })).toHaveFocus());
    });

    it('keeps the focused row rendered when the tree scrolls away from it', async () => {
      enableScrolling();
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      await user.tab();
      await user.keyboard('{ArrowDown}');

      const scroller = screen.getByRole('tree').parentElement as HTMLElement;
      scroller.scrollTop = 2_000 * 28;
      act(() => {
        scroller.dispatchEvent(new Event('scroll'));
      });

      await waitFor(() => expect(screen.queryByRole('link', { name: folder(1) })).not.toBeInTheDocument());
      expect(screen.getByRole('link', { name: folder(0) })).toHaveFocus();
    });

    it('expands and collapses with ArrowRight and ArrowLeft and moves to children and parents', async () => {
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      await user.tab();

      await user.keyboard('{ArrowRight}');
      expect(await link(folder(0))).toHaveFocus();
      await user.keyboard('{ArrowRight}');
      expect(await treeItem(folder(0))).toHaveAttribute('aria-expanded', 'true');
      expect(await link(folder(0))).toHaveFocus();
      await user.keyboard('{ArrowRight}');
      expect(await link('a')).toHaveFocus();
      await user.keyboard('{ArrowLeft}');
      expect(await link(folder(0))).toHaveFocus();
      await user.keyboard('{ArrowLeft}');
      expect(await treeItem(folder(0))).toHaveAttribute('aria-expanded', 'false');
      expect(screen.queryByRole('link', { name: 'a' })).not.toBeInTheDocument();
      await user.keyboard('{ArrowLeft}');
      expect(await link('Music root')).toHaveFocus();
      await user.keyboard('{ArrowLeft}');
      expect(await treeItem('Music root')).toHaveAttribute('aria-expanded', 'false');
      expect(screen.getAllByRole('treeitem')).toHaveLength(1);
    });

    it('opens the menu of the Tab stop with the keyboard, moves the focus into it and returns it to the button on Escape', async () => {
      mockLayout();
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      await user.tab();
      await user.tab();
      const button = screen.getByRole('button', { name: 'Actions for Music root' });
      expect(button).toHaveFocus();

      await user.keyboard('{Enter}');
      await waitFor(() => expect(document.activeElement?.closest('[data-menu-dropdown]')).not.toBeNull());
      await user.keyboard('{Escape}');
      await waitFor(() => expect(button).toHaveAttribute('aria-expanded', 'false'));
      expect(button).toHaveFocus();
    });
  });

  describe('mouse', () => {
    it('toggles a folder with its chevron without leaving the address', async () => {
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      const address = window.location.search;

      await user.click(screen.getByRole('button', { name: 'Collapse Music root' }));
      expect(screen.queryByRole('link', { name: folder(0) })).not.toBeInTheDocument();
      await user.click(screen.getByRole('button', { name: 'Expand Music root' }));
      await link(folder(0));
      await user.click(screen.getByRole('button', { name: `Expand ${folder(0)}` }));
      expect(await link('b')).toBeInTheDocument();
      expect(window.location.search).toBe(address);
    });

    it('navigates with a link and tells the shell, for the mobile menu to close', async () => {
      const user = userEvent.setup();
      const { onNavigate } = renderTree();

      await user.click(await link(folder(1)));
      expect(window.location.search).toBe('?dir=f0001');
      expect(onNavigate).toHaveBeenCalledTimes(1);
      expect(await treeItem(folder(1))).toHaveAttribute('aria-selected', 'true');
      expect(screen.getByRole('link', { name: folder(1) })).toHaveAttribute('aria-current', 'page');
    });

    it('lists folders named like properties of an object', async () => {
      const user = userEvent.setup();
      renderTree();
      await user.click(await screen.findByRole('button', { name: `Expand ${folder(1)}` }));

      for (const name of ['constructor', '__proto__', 'toString']) {
        expect(await link(name)).toBeInTheDocument();
      }
      await user.click(screen.getByRole('button', { name: 'Expand constructor' }));
      await waitFor(() => expect(screen.queryByRole('button', { name: 'Expand constructor' })).not.toBeInTheDocument());
      expect(screen.getByRole('link', { name: '__proto__' })).toBeInTheDocument();
    });

    it('hides the chevron of a folder whose listing came back empty', async () => {
      enableScrolling();
      const user = userEvent.setup();
      renderTree('f4000');
      await user.click(await screen.findByRole('button', { name: 'Expand f4000' }));
      await link('inner');

      await user.click(screen.getByRole('button', { name: 'Expand inner' }));
      await waitFor(() => expect(screen.queryByRole('button', { name: /(Expand|Collapse) inner/ })).not.toBeInTheDocument());
      expect(await treeItem('inner')).not.toHaveAttribute('aria-expanded');
    });
  });

  describe('folder menu', () => {
    beforeEach(mockLayout);

    it('starts a scan of the folder', async () => {
      const user = userEvent.setup();
      const { created } = renderTree();
      await link(folder(0));

      await user.click(screen.getByRole('button', { name: `Actions for ${folder(1)}` }));
      await user.click(await screen.findByRole('menuitem', { name: 'Scan this folder', hidden: true }));
      await waitFor(() => expect(created).toEqual([{ kind: 'scan', directory: folder(1) }]));
    });

    it.each([
      ['Music root', '/'],
      [folder(2), folder(2)],
    ])('copies the path of %s', async (name, copied) => {
      const user = userEvent.setup();
      renderTree();
      await link(folder(0));
      const writeText = vi.spyOn(navigator.clipboard, 'writeText');

      await user.click(screen.getByRole('button', { name: `Actions for ${name}` }));
      await user.click(await screen.findByRole('menuitem', { name: 'Copy path', hidden: true }));
      await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(copied));
    });
  });

  it('keeps the place of the tree on other pages without marking a folder', async () => {
    enableScrolling();
    mockLayout();
    window.history.replaceState(null, '', libraryHref('f4000/inner'));
    const user = userEvent.setup();
    const fake = createFakeApi({ jobs: [], items: {}, directories: library });
    render(
      <ViewStoreContext.Provider value={new ViewStore(null)}>
        <Providers api={fake.api}>
          <App />
        </Providers>
      </ViewStoreContext.Provider>,
    );
    const tree = await screen.findByRole('tree', { name: 'Music folders' });
    const scroller = tree.parentElement as HTMLElement;
    const treeLink = (name: string) => within(tree).findByRole('link', { name });
    const treeRow = async (name: string) => (await treeLink(name)).closest('[role="treeitem"]');
    expect(await treeRow('inner')).toHaveAttribute('aria-selected', 'true');

    const scrolledByUser = 3_000 * 28;
    scroller.scrollTop = scrolledByUser;
    act(() => {
      scroller.dispatchEvent(new Event('scroll'));
    });
    await waitFor(() => expect(within(tree).queryByRole('link', { name: 'f3005' })).toBeInTheDocument());
    const scrollRequestsBefore = scrollTo.mock.calls.length;
    const tabStop = () => tabStops().map((element) => element.getAttribute('aria-label') ?? element.textContent);
    expect(tabStop()).toEqual(['inner', 'Actions for inner']);

    for (const [page, path] of [['History', '/jobs'], ['Folder Automation', '/automation']] as const) {
      await user.click(screen.getAllByRole('link', { name: page })[0] as HTMLElement);
      await waitFor(() => expect(window.location.pathname).toBe(path));
      expect(scroller.scrollTop).toBe(scrolledByUser);
      expect(within(tree).queryAllByRole('treeitem', { selected: true })).toEqual([]);
      expect(tree.querySelector('[aria-current]')).toBeNull();
      expect(tabStop()).toEqual(['inner', 'Actions for inner']);
      expect(within(tree).getByRole('link', { name: 'inner' })).toBeInTheDocument();
    }

    await user.click(screen.getAllByRole('link', { name: 'Library' })[0] as HTMLElement);
    await waitFor(() => expect(window.location.pathname).toBe('/'));
    expect(scroller.scrollTop).toBe(scrolledByUser);
    expect(await treeRow('inner')).toHaveAttribute('aria-selected', 'true');
    expect(scrollTo).toHaveBeenCalledTimes(scrollRequestsBefore);
  });
});

describe('folder tree in the shell', () => {
  it('does not render rows again when the selection, the search or the shell state change', async () => {
    mockLayout();
    window.history.replaceState(null, '', libraryHref(''));
    const user = userEvent.setup();
    const store = new ViewStore(null);
    const fake = createFakeApi({ jobs: [], items: {}, directories: library });
    render(
      <ViewStoreContext.Provider value={store}>
        <Providers api={fake.api}>
          <App />
        </Providers>
      </ViewStoreContext.Provider>,
    );
    const settle = () => act(() => new Promise<void>((resolve) => window.setTimeout(resolve, 50)));
    await link(folder(0));
    await settle();
    const settled = rowRenders.length;
    expect(settled).toBeGreaterThan(0);

    act(() => store.update(CONSOLE_VIEW, { selected: ['file-1', 'file-2'], search: 'intro' }));
    await settle();
    expect(rowRenders).toHaveLength(settled);

    // Starting a job announces it through the shell, which changes the context every row could read.
    await user.click(screen.getByRole('button', { name: 'Actions for Music root' }));
    await user.click(await screen.findByRole('menuitem', { name: 'Scan this folder', hidden: true }));
    await waitFor(() => expect(fake.created).toHaveLength(1));
    await settle();
    expect(rowRenders.slice(settled).filter((path) => path !== '')).toEqual([]);
  });
});

