import type { MouseEvent, ReactNode } from 'react';
import { Link, useLocation } from 'react-router';
import { CONSOLE_VIEW, useViewStore } from '../console/viewStore';

export interface AlbumLocationState {
  libraryHref?: string;
  /** The track link pushed a separate history entry for the inspector. */
  trackEntry?: true;
}

export function albumHref(trackId: string): string {
  return `/albums/${encodeURIComponent(trackId)}`;
}

export function plainLinkClick(event: MouseEvent<HTMLAnchorElement>): boolean {
  return !event.defaultPrevented && event.button === 0 && !event.altKey && !event.ctrlKey && !event.metaKey && !event.shiftKey;
}

export function LibraryAlbumLink({ trackId, className, tabIndex, children }: {
  trackId: string;
  className?: string;
  tabIndex: number;
  children: ReactNode;
}) {
  const location = useLocation();
  const store = useViewStore();
  const state: AlbumLocationState = { libraryHref: `/${location.search}` };
  return (
    <Link
      to={albumHref(trackId)}
      state={state}
      className={className}
      tabIndex={tabIndex}
      data-library-album-link
      onClick={(event) => {
        if (plainLinkClick(event)) {
          store.writeScroll(CONSOLE_VIEW, window.scrollY);
          store.rememberAlbumOrigin(location.key, { trackId, top: event.currentTarget.getBoundingClientRect().top });
        }
      }}
    >{children}</Link>
  );
}
