import { MantineProvider } from '@mantine/core';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { useState, type ReactNode } from 'react';
import { I18nextProvider } from 'react-i18next';
import { BrowserRouter } from 'react-router';
import { ApiProvider } from '../api/ApiProvider';
import type { Api } from '../api/client';
import { appI18n } from '../i18n';
import { MotionProvider } from './motion';
import { theme } from './theme';

export function Providers({ api, children }: { api?: Api; children: ReactNode }) {
  const [queryClient] = useState(() => {
    const client = new QueryClient({ defaultOptions: { queries: { staleTime: 5_000, refetchOnWindowFocus: true } } });
    // Keep unsaved edits across dialog closes for this tab. Each draft is tied
    // to the exact file revision and removed after a successful submission.
    client.setQueryDefaults(['refinement', 'draft'], { gcTime: Infinity });
    return client;
  });

  return (
    <I18nextProvider i18n={appI18n}>
      <MantineProvider theme={theme} defaultColorScheme="auto">
        <QueryClientProvider client={queryClient}>
          <ApiProvider api={api}>
            <BrowserRouter><MotionProvider>{children}</MotionProvider></BrowserRouter>
          </ApiProvider>
        </QueryClientProvider>
      </MantineProvider>
    </I18nextProvider>
  );
}
