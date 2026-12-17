import { render, screen } from '@testing-library/react';
import { MotionGlobalConfig, processFrame } from 'motion/react';
import { expect, it } from 'vitest';
import { AnimatedNumber } from './AnimatedNumber';

it('reformats a running tween and retargets it from the current display while exposing the final text', () => {
  const previousTiming = MotionGlobalConfig.useManualTiming;
  MotionGlobalConfig.useManualTiming = true;
  const german = new Intl.NumberFormat('de-DE', { maximumFractionDigits: 0 });
  const english = new Intl.NumberFormat('en', { maximumFractionDigits: 0 });
  const germanCount = (value: number) => `${german.format(value)} bestätigt`;
  const englishCount = (value: number) => `${english.format(value)} confirmed`;
  processFrame(1000);
  const { container, rerender, unmount } = render(<AnimatedNumber value={0} format={germanCount} />);
  try {
    const display = container.querySelector('[aria-hidden="true"]')!;
    rerender(<AnimatedNumber value={9000} format={germanCount} />);
    expect(screen.getByText('9.000 bestätigt')).toBeInTheDocument();
    processFrame(1045);
    const intermediate = display.getAttribute('data-display')!;
    const count = Number(intermediate.replace(/\D/g, ''));
    expect(count).toBeGreaterThan(1000);
    expect(count).toBeLessThan(9000);

    rerender(<AnimatedNumber value={0} format={englishCount} />);
    expect(screen.getByText('0 confirmed')).toBeInTheDocument();
    expect(display).toHaveAttribute('data-display', englishCount(count));
    processFrame(1090);
    expect(Number(display.getAttribute('data-display')!.replace(/\D/g, ''))).toBeLessThan(count);
    processFrame(1245);
    expect(display).not.toHaveAttribute('data-display');

    rerender(<AnimatedNumber value={1234} format={englishCount} immediate />);
    expect(screen.getByText('1,234 confirmed')).toBeInTheDocument();
    expect(display).not.toHaveAttribute('data-display');
  } finally {
    unmount();
    MotionGlobalConfig.useManualTiming = previousTiming;
  }
});
