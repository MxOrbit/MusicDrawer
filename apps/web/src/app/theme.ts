import { createTheme, type MantineColorsTuple } from '@mantine/core';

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

export const SERIF_STACK = 'ui-serif, "Iowan Old Style", "Palatino Linotype", Palatino, Georgia, "Times New Roman", serif';
export const MONO_STACK = 'ui-monospace, "SF Mono", "Cascadia Mono", Menlo, Consolas, "Liberation Mono", monospace';

export const theme = createTheme({
  primaryColor: 'vermilion',
  primaryShade: { light: 7, dark: 4 },
  colors: { vermilion },
  fontFamily: 'system-ui, -apple-system, "Segoe UI", Roboto, "Helvetica Neue", Arial, sans-serif',
  fontFamilyMonospace: MONO_STACK,
  headings: { fontFamily: SERIF_STACK, fontWeight: '600' },
  defaultRadius: 'sm',
  cursorType: 'pointer',
  focusRing: 'auto',
});
