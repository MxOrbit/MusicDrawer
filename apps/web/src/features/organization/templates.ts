import type { RenameOptions } from '../../api/types';

/** The templates are shared by the folder form and the form for selected files, so one choice serves both. */
export const TEMPLATE_STORAGE_KEY = 'musicdrawer.rename-templates';

export const TEMPLATE_FIELDS = ['artist', 'album', 'title', 'track'] as const;
export type TemplateField = (typeof TEMPLATE_FIELDS)[number];

export const DEFAULT_RENAME_OPTIONS: RenameOptions = {
  album_template: '{track} - {title}',
  loose_template: '{artist} - {title}',
};

export type TemplateError =
  | { code: 'empty' }
  | { code: 'noField' }
  | { code: 'unbalanced' }
  | { code: 'pathSeparator' }
  | { code: 'unknownField'; field: string };

const PLACEHOLDER_PATTERN = /\{([^{}]*)\}/g;

export function validateTemplate(template: string): TemplateError | null {
  if (template.trim() === '') {
    return { code: 'empty' };
  }
  if (/[/\\]/.test(template)) {
    return { code: 'pathSeparator' };
  }

  let fieldCount = 0;
  for (const match of template.matchAll(PLACEHOLDER_PATTERN)) {
    const field = match[1] ?? '';
    if (!(TEMPLATE_FIELDS as readonly string[]).includes(field)) {
      return { code: 'unknownField', field: `{${field}}` };
    }
    fieldCount += 1;
  }

  const withoutPlaceholders = template.replace(PLACEHOLDER_PATTERN, '');
  if (/[{}]/.test(withoutPlaceholders)) {
    return { code: 'unbalanced' };
  }
  return fieldCount === 0 ? { code: 'noField' } : null;
}

export function insertField(
  template: string,
  field: string,
  selectionStart: number,
  selectionEnd: number,
): { value: string; caret: number } {
  const token = `{${field}}`;
  return {
    value: template.slice(0, selectionStart) + token + template.slice(selectionEnd),
    caret: selectionStart + token.length,
  };
}

export function parseStoredOptions(raw: string | undefined): RenameOptions {
  try {
    const parsed: unknown = raw === undefined ? null : JSON.parse(raw);
    if (typeof parsed === 'object' && parsed !== null) {
      const { album_template, loose_template } = parsed as Record<string, unknown>;
      if (typeof album_template === 'string' && typeof loose_template === 'string') {
        return { album_template, loose_template };
      }
    }
  } catch {
    // Fall through to defaults when the stored value is not valid JSON.
  }
  return DEFAULT_RENAME_OPTIONS;
}
