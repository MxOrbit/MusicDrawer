import { ActionIcon, Menu } from '@mantine/core';
import { IconChevronDown, IconChevronRight, IconDots, IconFolder } from '@tabler/icons-react';
import { useMutation, useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Link } from 'react-router';
import { useApi } from '../../api/ApiProvider';
import { baseName } from '../library/paths';
import { useCreateJob } from '../jobs/queries';
import { useShell } from './ShellContext';
import classes from './Sidebar.module.css';

/** An explicit address of a folder. The root is `?dir=`, so it differs from a bare `/` that returns to the folder the user left. */
export const libraryHref = (directory: string) => `/?dir=${encodeURIComponent(directory)}`;

function isAncestor(candidate: string, directory: string): boolean {
  return candidate === '' || directory === candidate || directory.startsWith(`${candidate}/`);
}

interface NodeProps {
  path: string;
  current: string;
  label: string;
  depth: number;
  defaultOpen?: boolean;
  onNavigate: () => void;
}

function Node({ path, current, label, depth, defaultOpen = false, onNavigate }: NodeProps) {
  const { t } = useTranslation();
  const api = useApi();
  const { open: openPanel, jobStarted, announce } = useShell();
  const [toggled, setToggled] = useState<boolean | null>(null);
  const onPath = isAncestor(path, current) && path !== current;
  const expanded = toggled ?? (defaultOpen || onPath);
  const isCurrent = path === current;
  const listing = useQuery({
    queryKey: ['directories', path],
    queryFn: ({ signal }) => api.listDirectories(path, signal),
    enabled: expanded,
    retry: false,
    staleTime: 30_000,
  });
  const scan = useCreateJob((job) => {
    announce(t('inspector.started', { kind: t('jobKind.scan') }));
    jobStarted(job);
  });
  const copy = useMutation({ mutationFn: (value: string) => navigator.clipboard.writeText(value) });
  const children = listing.data?.directories ?? [];
  // A folder is known to have no subfolders only after its listing came back empty.
  const leaf = listing.isSuccess && children.length === 0;

  return (
    <li role="treeitem" aria-expanded={expanded} aria-selected={isCurrent}>
      <div className={classes.node} data-current={isCurrent || undefined} style={{ paddingInlineStart: `${depth * 0.75}rem` }}>
        {leaf ? (
          <span className={classes.chevronSpace} aria-hidden />
        ) : (
          <button
            type="button"
            className={classes.chevron}
            aria-label={expanded ? t('folders.collapse', { name: label }) : t('folders.expand', { name: label })}
            onClick={() => setToggled(!expanded)}
          >
            {expanded ? <IconChevronDown size={12} aria-hidden /> : <IconChevronRight size={12} aria-hidden />}
          </button>
        )}
        <Link className={classes.nodeLink} to={libraryHref(path)} title={path === '' ? undefined : `/${path}`} aria-current={isCurrent ? 'page' : undefined} onClick={onNavigate}>
          <IconFolder size={14} aria-hidden style={{ verticalAlign: '-2px', marginInlineEnd: 4 }} />
          {label}
        </Link>
        <Menu position="bottom-end" withinPortal>
          <Menu.Target>
            <ActionIcon className={classes.nodeMenu} variant="subtle" color="gray" size="sm" aria-label={t('folders.menu', { name: label })}>
              <IconDots size={14} aria-hidden />
            </ActionIcon>
          </Menu.Target>
          <Menu.Dropdown>
            <Menu.Item onClick={() => scan.mutate({ kind: 'scan', directory: path })}>{t('folders.scan')}</Menu.Item>
            <Menu.Item onClick={() => openPanel({ mode: 'action', kind: 'tag', target: { kind: 'folder', directory: path } })}>{t('folders.runJob')}</Menu.Item>
            <Menu.Item onClick={() => copy.mutate(path === '' ? '/' : path)}>{t('folders.copyPath')}</Menu.Item>
          </Menu.Dropdown>
        </Menu>
      </div>
      {expanded && children.length > 0 ? (
        <ul className={classes.treeChildren} role="group">
          {children.map((child) => (
            <Node key={child} path={child} current={current} label={baseName(child)} depth={depth + 1} onNavigate={onNavigate} />
          ))}
        </ul>
      ) : null}
    </li>
  );
}

/** The folders of the music library, loaded one level at a time. */
export function FolderTree({ current, onNavigate }: { current: string; onNavigate: () => void }) {
  const { t } = useTranslation();
  return (
    <ul className={classes.tree} role="tree" aria-label={t('folders.label')}>
      <Node path="" current={current} label={t('directoryPicker.root')} depth={0} defaultOpen onNavigate={onNavigate} />
    </ul>
  );
}
