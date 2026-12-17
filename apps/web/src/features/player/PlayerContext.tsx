import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useApi } from '../../api/ApiProvider';

export interface Track {
  fileId: string;
  revision: string;
  name: string;
}

interface PlayerState {
  track: Track | null;
  playing: boolean;
  failed: boolean;
  position: number;
  duration: number;
  /** Starts the track, or toggles it when it is the current one. Playback only starts on user action. */
  toggle: (track: Track) => void;
  pause: () => void;
  seek: (seconds: number) => void;
  stop: () => void;
}

const PlayerContext = createContext<PlayerState | null>(null);

/** Owns the one audio element of the app, so playback continues while the user browses. */
export function PlayerProvider({ children }: { children: ReactNode }) {
  const api = useApi();
  const audio = useRef<HTMLAudioElement>(null);
  const [track, setTrack] = useState<Track | null>(null);
  const [playing, setPlaying] = useState(false);
  const [failed, setFailed] = useState(false);
  const [position, setPosition] = useState(0);
  const [duration, setDuration] = useState(0);

  const toggle = useCallback((next: Track) => {
    const element = audio.current;
    if (element === null) return;
    if (track?.fileId === next.fileId && track.revision === next.revision && !failed) {
      if (element.paused) void element.play().catch(() => setFailed(true));
      else element.pause();
      return;
    }
    setFailed(false);
    setPosition(0);
    setDuration(0);
    setTrack(next);
    element.src = api.viewerAudioUrl(next.fileId, next.revision);
    void element.play().catch(() => setFailed(true));
  }, [api, failed, track]);

  const pause = useCallback(() => audio.current?.pause(), []);
  const seek = useCallback((seconds: number) => {
    const element = audio.current;
    if (element !== null && Number.isFinite(element.duration)) {
      element.currentTime = Math.max(0, Math.min(seconds, element.duration));
      setPosition(element.currentTime);
    }
  }, []);
  const stop = useCallback(() => {
    const element = audio.current;
    if (element) {
      element.pause();
      element.removeAttribute('src');
      element.load();
    }
    setTrack(null);
    setPlaying(false);
    setPosition(0);
    setDuration(0);
  }, []);

  useEffect(() => {
    const element = audio.current;
    if (element === null) return;
    const sync = () => {
      setPosition(element.currentTime);
      setDuration(Number.isFinite(element.duration) ? element.duration : 0);
    };
    const events: [string, () => void][] = [
      ['play', () => setPlaying(true)],
      ['pause', () => { sync(); setPlaying(false); }],
      ['ended', () => { sync(); setPlaying(false); }],
      ['timeupdate', sync],
      ['loadedmetadata', sync],
      ['seeked', sync],
      ['error', () => { setFailed(true); setPlaying(false); }],
    ];
    for (const [name, handler] of events) element.addEventListener(name, handler);
    return () => {
      for (const [name, handler] of events) element.removeEventListener(name, handler);
    };
  }, []);

  const value = useMemo(
    () => ({ track, playing, failed, position, duration, toggle, pause, seek, stop }),
    [track, playing, failed, position, duration, toggle, pause, seek, stop],
  );
  return (
    <PlayerContext.Provider value={value}>
      {children}
      <audio ref={audio} preload="none" hidden />
    </PlayerContext.Provider>
  );
}

export function usePlayer(): PlayerState {
  const value = useContext(PlayerContext);
  if (value === null) throw new Error('usePlayer must be used inside PlayerProvider');
  return value;
}
