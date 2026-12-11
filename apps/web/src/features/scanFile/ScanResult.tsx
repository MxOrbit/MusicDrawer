import { Alert, Badge, Button, Group, Loader, Text } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { FileScanResult } from '../../api/types';
import { OBSERVATION_COLORS } from '../files/FileRow';
import { isStopped, scanErrorMessage, type useScanFile } from './useScanFile';

interface ScanResultProps {
  result: FileScanResult;
  /** The path that was scanned. It names the file when the answer holds no record. */
  scannedPath: string;
  /** Opens the record the scan left at the path. Without it the result offers nothing to open. */
  onOpen?: (file: { id: string; path: string }) => void;
  /** Offers to open the file for every outcome that leaves one. Otherwise only a replacement offers it. */
  alwaysOfferOpen?: boolean;
}

/** What one scan found. It never carries the selection or job results of an old file to the new one. */
export function ScanResult({ result, scannedPath, onOpen, alwaysOfferOpen = false }: ScanResultProps) {
  const { t } = useTranslation();
  const path = result.file?.path ?? scannedPath;
  const file = result.file;
  const openable = file !== null && result.change !== 'removed' && (result.change === 'replaced' || alwaysOfferOpen);
  const messageKey = result.change === 'replaced' && file === null ? 'replacedUnreadable' : result.change;
  return (
    <Alert color={OBSERVATION_COLORS[result.change]} variant="light" role="status" p="xs">
      <Group gap="xs" align="flex-start" wrap="nowrap">
        <Badge variant="light" color={OBSERVATION_COLORS[result.change]} size="sm" style={{ flex: 'none' }}>
          {t(`observation.${result.change}`)}
        </Badge>
        <Text size="sm" dir="auto" style={{ overflowWrap: 'anywhere' }}>{t(`scanFile.result.${messageKey}`, { path })}</Text>
      </Group>
      {openable && onOpen !== undefined ? (
        <Button mt="xs" size="compact-sm" variant="default" onClick={() => onOpen(file)}>
          {t('scanFile.openCurrent')}
        </Button>
      ) : null}
    </Alert>
  );
}

interface ScanOutcomeProps extends Pick<ScanResultProps, 'onOpen' | 'alwaysOfferOpen'> {
  scan: ReturnType<typeof useScanFile>;
}

/** The progress, the result or the failure of the latest scan, as one live region. */
export function ScanOutcome({ scan, onOpen, alwaysOfferOpen }: ScanOutcomeProps) {
  const { t } = useTranslation();
  const scannedPath = scan.variables ?? '';
  if (scan.isPending) {
    return (
      <Group gap="xs" role="status">
        <Loader size="xs" />
        <Text size="sm" dir="auto" style={{ overflowWrap: 'anywhere', flex: 1 }}>{t('scanFile.scanning', { path: scannedPath })}</Text>
        <Button size="compact-sm" variant="subtle" onClick={scan.stop}>{t('scanFile.stop')}</Button>
      </Group>
    );
  }
  if (scan.isError) {
    return isStopped(scan.error) ? (
      <Alert color="yellow" variant="light" role="status" p="xs">{t('scanFile.stopped')}</Alert>
    ) : (
      <Alert color="red" variant="light" role="alert" p="xs">{scanErrorMessage(t, scan.error)}</Alert>
    );
  }
  return scan.isSuccess ? <ScanResult result={scan.data} scannedPath={scannedPath} onOpen={onOpen} alwaysOfferOpen={alwaysOfferOpen} /> : null;
}
