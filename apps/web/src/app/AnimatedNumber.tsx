import { animate, useMotionValue, useMotionValueEvent, type MotionValue } from 'motion/react';
import { useLayoutEffect, useMemo, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { uiTransition, useReducedUiMotion } from './motion';
import classes from './AnimatedNumber.module.css';

export function useAnimatedValue(value: number, immediate = false): MotionValue<number> {
  const reduced = useReducedUiMotion();
  const visual = useMotionValue(value);

  useLayoutEffect(() => {
    const current = visual.get();
    if (immediate || reduced || !Number.isFinite(current) || !Number.isFinite(value)) {
      visual.jump(value);
    } else if (!Object.is(current, value)) {
      const animation = animate(visual, value, uiTransition);
      return () => animation.stop();
    }
  }, [immediate, reduced, value, visual]);

  return visual;
}

interface AnimatedNumberProps {
  value: number;
  format?: (value: number) => string;
  immediate?: boolean;
  className?: string;
}

export function AnimatedNumber({ value, format, immediate, className }: AnimatedNumberProps) {
  const { i18n } = useTranslation();
  const locale = i18n.resolvedLanguage ?? i18n.language;
  const formatNumber = useMemo(() => new Intl.NumberFormat(locale).format, [locale]);
  const formatValue = format ?? formatNumber;
  const finalText = formatValue(value);
  const roundIntermediate = format === undefined && Number.isInteger(value);
  const visual = useAnimatedValue(value, immediate);
  const visualRef = useRef<HTMLSpanElement>(null);

  function updateVisual(current: number) {
    const element = visualRef.current;
    if (!element) return;
    const text = current === value ? finalText : formatValue(roundIntermediate ? Math.round(current) || 0 : current);
    const displayText = text === finalText ? undefined : text;
    if (element.dataset.display === displayText) return;
    if (displayText === undefined) element.removeAttribute('data-display');
    else element.dataset.display = displayText;
  }

  useMotionValueEvent(visual, 'change', updateVisual);
  useLayoutEffect(() => {
    updateVisual(visual.get());
  });

  return (
    <span className={className ? `${classes.number} ${className}` : classes.number}>
      <span className={classes.value}>{finalText}</span>
      {/* Generated content keeps the visual tween outside the accessible text and DOM text queries. */}
      <span className={classes.visual} ref={visualRef} aria-hidden="true" />
    </span>
  );
}
