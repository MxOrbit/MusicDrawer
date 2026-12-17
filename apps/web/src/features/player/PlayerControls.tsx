import { ActionIcon, Slider, Text } from '@mantine/core';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { MotionFade } from '../../app/MotionFade';
import { useFormatters } from '../../i18n/format';
import { usePlayer, type Track } from './PlayerContext';
import { PlaybackIcon } from './PlaybackIcon';
import classes from './Player.module.css';

/** Play, pause and seek for one file. Other files keep playing until the user starts this one. */
export function PlayerControls({ track }: { track: Track }) {
  const { t } = useTranslation();
  const format = useFormatters();
  const player = usePlayer();
  const current = player.track?.fileId === track.fileId && player.track.revision === track.revision;
  const playing = current && player.playing;
  const duration = current ? player.duration : 0;
  const [scrub, setScrub] = useState<{ track: Track; seconds: number } | null>(null);
  const gesture = useRef<{ position: number | null; release: number | null } | null>(null);
  const keyboard = useRef(false);
  const seek = player.seek;
  const preview = scrub?.track.fileId === track.fileId && scrub.track.revision === track.revision ? scrub.seconds : null;
  const position = current ? Math.min(preview ?? player.position, Math.max(duration, 1)) : 0;
  const formatTime = (seconds: number) => format.duration(seconds * 1000);

  function clearGesture() {
    const release = gesture.current?.release;
    if (release != null) cancelAnimationFrame(release);
    gesture.current = null;
  }

  useEffect(() => {
    function release() {
      const active = gesture.current;
      if (!active || active.release !== null) return;
      // Mantine queues pointer movement in rAF. Commit after the final queued move.
      active.release = requestAnimationFrame(() => {
        if (gesture.current !== active) return;
        if (active.position !== null) seek(active.position);
        gesture.current = null;
        setScrub(null);
      });
    }
    function cancel() {
      clearGesture();
      setScrub(null);
    }
    window.addEventListener('mouseup', release);
    window.addEventListener('touchend', release);
    window.addEventListener('touchcancel', cancel);
    return () => {
      clearGesture();
      window.removeEventListener('mouseup', release);
      window.removeEventListener('touchend', release);
      window.removeEventListener('touchcancel', cancel);
    };
  }, [seek, track.fileId, track.revision]);

  function beginScrub() {
    clearGesture();
    if (current && duration > 0) gesture.current = { position: null, release: null };
  }

  return (
    <div className={classes.controls}>
      <ActionIcon
        size="lg"
        radius="xl"
        variant="filled"
        aria-label={playing ? t('player.pause', { name: track.name }) : t('player.play', { name: track.name })}
        onClick={() => player.toggle(track)}
      >
        <PlaybackIcon playing={playing} size={18} />
      </ActionIcon>
      <div className={classes.seek}
        onMouseDownCapture={(event) => { if (event.button === 0) beginScrub(); }}
        onTouchStartCapture={beginScrub}
        onKeyDownCapture={() => {
          keyboard.current = true;
          queueMicrotask(() => { keyboard.current = false; });
        }}>
        <Slider
          classNames={{ label: classes.time }}
          size="sm"
          min={0}
          max={Math.max(duration, 1)}
          step={1}
          value={position}
          disabled={!current || duration === 0}
          label={formatTime}
          thumbLabel={t('player.seek')}
          thumbValueText={formatTime}
          onChange={(seconds) => {
            if (keyboard.current || gesture.current === null) return;
            gesture.current.position = seconds;
            setScrub({ track, seconds });
          }}
          onChangeEnd={(seconds) => {
            if (!keyboard.current) return;
            clearGesture();
            setScrub(null);
            seek(seconds);
          }}
        />
      </div>
      <Text size="xs" c="dimmed" className={classes.time}>
        {formatTime(position)}
        {duration > 0 ? ` / ${formatTime(duration)}` : ''}
      </Text>
      {current && player.failed ? <MotionFade><Text size="xs" c="red" role="alert">{t('viewer.playFailed')}</Text></MotionFade> : null}
    </div>
  );
}
