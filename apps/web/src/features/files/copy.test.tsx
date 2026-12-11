import { act, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { Providers } from '../../app/Providers';
import { useCopyPaths } from './copy';

function setClipboard(writeText: (text: string) => Promise<void>) {
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } });
}

describe('copying paths', () => {
  afterEach(() => vi.restoreAllMocks());

  it('reports each copy to the latest-notice sink, so an earlier message cannot hide it', async () => {
    const written: string[] = [];
    setClipboard(async (text) => void written.push(text));
    const notices: string[] = [];
    const { result } = renderHook(() => useCopyPaths((message) => notices.push(message)), { wrapper: Providers });

    await act(() => result.current.copy(['a.flac', 'b.flac']));
    await act(() => result.current.copy([]));

    expect(written).toEqual(['a.flac\nb.flac']);
    expect(notices).toEqual(['Copied 2 paths.', 'No files to copy.']);
  });

  it('clears the notice and offers the text for manual copying when the browser refuses', async () => {
    setClipboard(() => Promise.reject(new Error('denied')));
    const notices: string[] = [];
    const { result } = renderHook(() => useCopyPaths((message) => notices.push(message)), { wrapper: Providers });

    await act(() => result.current.copy(['a.flac']));

    expect(notices).toEqual(['']);
  });
});
