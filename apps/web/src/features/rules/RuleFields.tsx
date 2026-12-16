import { CleanupFields } from '../cleanup/CleanupFields';
import { MusicArchiveFields } from '../musicArchive/MusicArchiveFields';
import { TaggingFields } from '../tagging/TaggingFields';
import { taggingValues, type RuleForm } from './form';

export function RuleFields({ form, onChange, showErrors, catalogs, directory }: {
  form: RuleForm;
  onChange: (form: RuleForm) => void;
  showErrors: boolean;
  catalogs?: readonly Catalog[];
  directory?: string;
}) {
  switch (form.kind) {
    case 'tag':
      return <TaggingFields value={taggingValues(form.value, catalogs)} onChange={(value) => onChange({ kind: form.kind, value })} showDecisionNotice={false} />;
    case 'archive_music':
      return <MusicArchiveFields value={form.value} onChange={(value) => onChange({ kind: form.kind, value })} showErrors={showErrors} scopeDirectory={directory} />;
    case 'cleanup_scan':
      return <CleanupFields value={form.value} onChange={(value) => onChange({ kind: form.kind, value })} />;
  }
}
import type { Catalog } from '../../api/refinement';
