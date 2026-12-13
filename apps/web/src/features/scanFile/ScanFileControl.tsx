import { Button, Stack, Text } from '@mantine/core';
import { IconFileSearch } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { ScanOutcome } from './ScanResult';
import { useOpenCurrentFile } from './useOpenCurrentFile';
import { useScanFile } from './useScanFile';

/** Reads one file again after a job could not process it, and shows the answer in place. */
export function ScanFileControl({ path, openKnown }: { path: string; openKnown?: boolean }) {
  const { t } = useTranslation();
  const scan = useScanFile();
  const openCurrent = useOpenCurrentFile();
  return (
    <Stack gap="xs">
      <Button
        size="compact-sm"
        variant="default"
        style={{ alignSelf: 'flex-start' }}
        leftSection={<IconFileSearch size={14} aria-hidden />}
        loading={scan.isPending}
        onClick={() => scan.mutate(path)}
      >
        {t('scanFile.action')}
      </Button>
      <Text size="xs" c="dimmed">{t('scanFile.actionHint')}</Text>
      <ScanOutcome scan={scan} onOpen={openCurrent} openKnown={openKnown} />
    </Stack>
  );
}
