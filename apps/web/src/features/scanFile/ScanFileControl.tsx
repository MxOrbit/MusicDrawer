import { Button, Stack, Text } from '@mantine/core';
import { IconFileSearch } from '@tabler/icons-react';
import { useTranslation } from 'react-i18next';
import { ScanOutcome } from './ScanResult';
import { useOpenCurrentFile, type ScanContext } from './useOpenCurrentFile';
import { useScanFile } from './useScanFile';

interface ScanFileControlProps {
  /** The root-relative path of the file the inspector shows. */
  path: string;
  /** Where the inspector was opened. A job opens a replacement in the library. */
  context: ScanContext;
}

/** Scans the file of the open inspector again and shows the answer in place. */
export function ScanFileControl({ path, context }: ScanFileControlProps) {
  const { t } = useTranslation();
  const scan = useScanFile();
  const openCurrent = useOpenCurrentFile(context);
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
      <ScanOutcome scan={scan} onOpen={openCurrent} />
    </Stack>
  );
}
