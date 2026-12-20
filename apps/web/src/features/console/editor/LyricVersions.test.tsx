import { MantineProvider } from '@mantine/core';
import { render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { describe, expect, it, vi } from 'vitest';
import type { components } from '../../../api/schema';
import '../../../i18n';
import { LyricVersions } from './LyricVersions';
import type { EditorFile } from './types';

type LyricEdit = components['schemas']['LyricEdit'];
type LyricVersion = components['schemas']['LyricVersion'];

const english: LyricVersion = {
  id: 'en', language: 'eng', kind: 'lyrics', timed: true, text: '[00:01.00]First line', editable: true,
};
const japanese: LyricVersion = {
  id: 'ja-sidecar', language: 'ja', kind: 'translation', timed: false, text: '翻訳', editable: false, path: 'track.ja.lrc',
};

function editorFile(versions: LyricVersion[]): EditorFile & { lyric_versions: LyricVersion[] } {
  return {
    file_id: 'track', path: 'track.flac', revision: 'rev-1', tags: {}, has_cover: false, lyric_versions: versions,
  };
}

function setup(versions: LyricVersion[] = [], disabled = false) {
  const onChange = vi.fn<(edits: LyricEdit[]) => void>();
  const user = userEvent.setup({ applyAccept: false });
  const file = editorFile(versions);
  function Harness() {
    const [edits, setEdits] = useState<LyricEdit[]>([]);
    return (
      <MantineProvider>
        <LyricVersions file={file} edits={edits} disabled={disabled}
          onChange={(next) => { onChange(next); setEdits(next); }}
        />
      </MantineProvider>
    );
  }
  render(<Harness />);
  return { user, onChange };
}

describe('lyric versions', () => {
  it('shows each language and version independently and only offers a copy for a sidecar', async () => {
    const { user, onChange } = setup([english, japanese]);
    expect(screen.getByRole('heading', { name: 'English (eng)' })).toBeVisible();
    expect(screen.getByRole('heading', { name: 'Japanese (jpn)' })).toBeVisible();
    expect(screen.queryByRole('textbox')).not.toBeInTheDocument();

    const [original, sidecar] = screen.getAllByRole('listitem');
    expect(within(original!).getByText('Timed')).toBeVisible();
    expect(within(original!).getByText('Embedded')).toBeVisible();
    await user.click(within(original!).getByText('Preview'));
    expect(within(original!).getByText('[00:01.00]First line')).toBeVisible();
    expect(within(sidecar!).getByText('Translation')).toBeVisible();
    expect(within(sidecar!).getByText('Untimed')).toBeVisible();
    expect(within(sidecar!).getByText('Read-only')).toBeVisible();
    expect(within(sidecar!).getByText('track.ja.lrc')).toBeVisible();
    expect(within(sidecar!).queryByRole('button', { name: 'Remove version' })).not.toBeInTheDocument();
    expect(within(sidecar!).queryByRole('button', { name: 'Replace from file' })).not.toBeInTheDocument();
    await user.click(within(sidecar!).getByRole('button', { name: 'Copy as embedded' }));
    expect(screen.getByRole('combobox', { name: 'Language code' })).toHaveValue('jpn');
    await user.click(screen.getByRole('button', { name: 'Keep change' }));
    expect(onChange).toHaveBeenLastCalledWith([{ language: 'jpn', kind: 'translation', text: '翻訳' }]);
    expect(within(sidecar!).getByText('track.ja.lrc')).toBeVisible();
  });

  it('imports UTF-8 LRC by language and type and can undo the new version', async () => {
    const { user, onChange } = setup();
    await user.click(screen.getByRole('button', { name: 'Import lyrics' }));
    const language = screen.getByRole('combobox', { name: 'Language code' });
    await user.type(language, 'zzz');
    const lyrics = '[00:04.20]花火';
    await user.upload(screen.getByLabelText('Lyric file'), new File(['\uFEFF', lyrics], 'song.LRC'));
    expect(await screen.findByText(lyrics)).toBeVisible();
    expect(screen.getByRole('button', { name: 'Keep change' })).toBeDisabled();
    await user.clear(language);
    await user.type(language, 'jpn');
    await user.selectOptions(screen.getByRole('combobox', { name: 'Lyric type' }), 'romanization');
    await user.click(screen.getByRole('button', { name: 'Keep change' }));
    expect(onChange).toHaveBeenLastCalledWith([{ language: 'jpn', kind: 'romanization', text: lyrics }]);
    expect(screen.getByText('Will be added')).toBeVisible();
    expect(screen.getByText('Timed')).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Undo change' }));
    expect(onChange).toHaveBeenLastCalledWith([]);
  });

  it('replaces and removes by version ID and can undo each action', async () => {
    const { user, onChange } = setup([english]);
    await user.click(screen.getByRole('button', { name: 'Replace from file' }));
    await user.upload(screen.getByLabelText('Lyric file'), new File(['New words'], 'lyrics.txt'));
    await screen.findByText('New words');
    await user.click(screen.getByRole('button', { name: 'Keep change' }));
    expect(onChange).toHaveBeenLastCalledWith([{ id: 'en', language: 'eng', kind: 'lyrics', text: 'New words' }]);
    expect(screen.getByText('Will be replaced')).toBeVisible();
    expect(screen.getByText('Untimed')).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Undo change' }));
    expect(screen.getByText('Timed')).toBeVisible();

    await user.click(screen.getByRole('button', { name: 'Remove version' }));
    expect(onChange).toHaveBeenLastCalledWith([{ id: 'en', language: 'eng', kind: 'lyrics' }]);
    expect(screen.getByText('Will be removed')).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Undo change' }));
    expect(onChange).toHaveBeenLastCalledWith([]);
    expect(screen.queryByText('Will be removed')).not.toBeInTheDocument();
  });

  it.each([
    ['track.eng.srt', '1\r\n01:02:03,500 --> 01:02:07,000\r\n<i>First cue</i>', '[62:03.500]First cue'],
    ['track.eng.vtt', 'WEBVTT\n\n00:03.500 --> 00:07.000\nFirst cue', '[00:03.500]First cue'],
    ['track.eng.ass', '[Events]\nFormat: Start, End, Text\nDialogue: 0:00:03.50,0:00:07.00,{\\i1}First, cue', '[00:03.500]First, cue'],
  ])('copies timing from %s as embedded LRC', async (path, text, expected) => {
    const { user, onChange } = setup([{ ...english, path, text, kind: 'subtitles', editable: false }]);
    await user.click(screen.getByRole('button', { name: 'Copy as embedded' }));
    expect(screen.getByText(expected)).toBeVisible();
    await user.click(screen.getByRole('button', { name: 'Keep change' }));
    expect(onChange).toHaveBeenLastCalledWith([{ language: 'eng', kind: 'subtitles', text: expected }]);
  });

  it('enforces the byte limit, extension and text encoding before staging', async () => {
    const { user, onChange } = setup();
    await user.click(screen.getByRole('button', { name: 'Import lyrics' }));
    const input = screen.getByLabelText('Lyric file');
    const keep = screen.getByRole('button', { name: 'Keep change' });
    await user.upload(input, new File(['é'.repeat(128 * 1024 + 1)], 'large.lrc'));
    expect(screen.getByRole('alert')).toHaveTextContent('The lyric exceeds 256 KiB.');
    await user.upload(input, new File(['Words'], 'lyrics.srt'));
    expect(screen.getByRole('alert')).toHaveTextContent('Choose an LRC or TXT file.');
    await user.upload(input, new File([new Uint8Array([0xff])], 'broken.txt'));
    expect(await screen.findByRole('alert')).toHaveTextContent('could not be read as UTF-8');
    await user.upload(input, new File([' \n'], 'empty.txt'));
    expect(await screen.findByRole('alert')).toHaveTextContent('The lyric file is empty.');
    expect(keep).toBeDisabled();
    expect(onChange).not.toHaveBeenCalled();

    const max = 'é'.repeat(128 * 1024);
    await user.upload(input, new File([max], 'limit.txt'));
    await screen.findByText(max);
    await user.click(keep);
    expect(onChange).toHaveBeenLastCalledWith([{ language: null, kind: 'lyrics', text: max }]);
  });

  it('allows reading and disables all mutations when the parent disables editing', async () => {
    const { user, onChange } = setup([english, japanese], true);
    for (const name of ['Import lyrics', 'Replace from file', 'Remove version', 'Copy as embedded']) {
      expect(screen.getByRole('button', { name })).toBeDisabled();
    }
    await user.click(screen.getAllByText('Preview')[0]!);
    expect(screen.getByText('[00:01.00]First line')).toBeVisible();
    expect(onChange).not.toHaveBeenCalled();
  });
});
