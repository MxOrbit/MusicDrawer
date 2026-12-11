import { Button, Stack, Text, TextInput } from '@mantine/core';
import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import classes from '../shell/Inspector.module.css';
import { checkScanPath, prefillPath, type ScanPathProblem } from './path';
import { ScanOutcome } from './ScanResult';
import { useOpenCurrentFile } from './useOpenCurrentFile';
import { useScanFile } from './useScanFile';

interface ScanFilePanelProps {
  /** The folder the library shows. The path starts there. */
  directory: string;
  onClose: () => void;
}

/** Scans one file whose path the user knows, even when the list does not show it yet. */
export function ScanFilePanel({ directory, onClose }: ScanFilePanelProps) {
  const { t } = useTranslation();
  const [value, setValue] = useState(prefillPath(directory));
  const [problem, setProblem] = useState<ScanPathProblem | null>(null);
  const scan = useScanFile();
  const openCurrent = useOpenCurrentFile('library');
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    const field = input.current;
    field?.focus();
    field?.setSelectionRange(field.value.length, field.value.length);
  }, []);

  function submit() {
    const checked = checkScanPath(value);
    if ('problem' in checked) {
      setProblem(checked.problem);
      return;
    }
    setProblem(null);
    scan.mutate(checked.path);
  }

  return (
    <form
      className={classes.form}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        submit();
      }}
    >
      <div className={classes.body}>
        <Stack gap="md">
          <TextInput
            ref={input}
            label={t('scanFile.pathLabel')}
            description={directory === '' ? t('scanFile.pathHint') : t('scanFile.pathHintFolder', { folder: `/${directory}` })}
            value={value}
            onChange={(event) => {
              setValue(event.currentTarget.value);
              setProblem(null);
              if (!scan.isPending) scan.reset();
            }}
            error={problem === null ? undefined : t(`scanFile.problem.${problem}`)}
            spellCheck={false}
            autoCapitalize="off"
            autoComplete="off"
            dir="auto"
            classNames={{ input: classes.pathInput }}
          />
          <Text size="xs" c="dimmed">{t('scanFile.actionHint')}</Text>
          <ScanOutcome scan={scan} onOpen={openCurrent} alwaysOfferOpen />
        </Stack>
      </div>
      <div className={classes.footer}>
        <Button variant="default" onClick={onClose}>{t('inspector.close')}</Button>
        <Button type="submit" loading={scan.isPending}>{t('scanFile.action')}</Button>
      </div>
    </form>
  );
}
