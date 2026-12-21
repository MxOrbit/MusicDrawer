import { Text } from '@mantine/core';
import { useState } from 'react';
import { CoverPreview } from './CoverPreview';
import type { FileDraft } from './fileDraft';
import { fileSearchTerms, FindRelease } from './FindRelease';
import { releaseUrl, SourceLink } from './SourceLink';
import type { EditorFile, ReleaseSummary } from './types';
import classes from './Cover.module.css';

interface CoverSearchProps {
  file: EditorFile;
  draft: FileDraft;
  disabled: boolean;
  onReplace: (base64: string) => void;
}

export function CoverSearch({ file, draft, disabled, onReplace }: CoverSearchProps) {
  const [chosen, setChosen] = useState<ReleaseSummary | null>(null);
  return (
    <fieldset className={classes.search} disabled={disabled}>
      <FindRelease
        mode="cover"
        {...fileSearchTerms(file, draft)}
        chosen={chosen}
        onSearch={() => setChosen(null)}
        onChoose={setChosen}
      />
      {chosen && (
        <div className={classes.detail}>
          <Text size="sm" fw={600} lineClamp={2} title={chosen.title}>{[chosen.title, chosen.artist].filter(Boolean).join(' · ')}</Text>
          <SourceLink source={chosen.source} title={chosen.title} href={releaseUrl(chosen)} />
          <CoverPreview
            key={`${chosen.source}:${chosen.id}`}
            release={chosen}
            current={draft.cover}
            disabled={disabled}
            onReplace={onReplace}
            large
          />
        </div>
      )}
    </fieldset>
  );
}
