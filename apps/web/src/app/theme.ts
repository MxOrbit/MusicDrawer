import { Badge, createTheme, Modal, type MantineColorsTuple } from '@mantine/core';
import { motionDuration, motionEase } from './motion';

const vermilion: MantineColorsTuple = [
  '#fff1ec',
  '#ffdfd4',
  '#ffbca5',
  '#ff9576',
  '#fa7550',
  '#f05f37',
  '#e0522a',
  '#b93d1b',
  '#9c3216',
  '#822a12',
];

const SANS_STACK = 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif';
export const MONO_STACK = 'ui-monospace, "SF Mono", "Cascadia Mono", Menlo, Consolas, "Liberation Mono", monospace';

export const theme = createTheme({
  primaryColor: 'vermilion',
  primaryShade: { light: 7, dark: 7 },
  colors: { vermilion },
  fontFamily: SANS_STACK,
  fontFamilyMonospace: MONO_STACK,
  headings: {
    fontFamily: SANS_STACK,
    fontWeight: '600',
    sizes: {
      h1: { fontSize: '1.375rem', lineHeight: '1.3' },
      h2: { fontSize: '1.125rem', lineHeight: '1.35' },
      h3: { fontSize: '1rem', lineHeight: '1.4' },
      h4: { fontSize: '0.9375rem', lineHeight: '1.4' },
      h5: { fontSize: '0.875rem', lineHeight: '1.4' },
    },
  },
  defaultRadius: 'sm',
  cursorType: 'pointer',
  focusRing: 'auto',
  respectReducedMotion: true,
  components: {
    Badge: Badge.extend({ defaultProps: { radius: 'sm' }, styles: { root: { textTransform: 'none', fontWeight: 600 } } }),
    Modal: Modal.extend({
      defaultProps: {
        radius: 'md',
        overlayProps: { backgroundOpacity: 0.45, blur: 2 },
        transitionProps: { transition: 'fade-down', duration: motionDuration, timingFunction: `cubic-bezier(${motionEase.join(', ')})` },
      },
      styles: { title: { fontWeight: 600 } },
    }),
  },
});
