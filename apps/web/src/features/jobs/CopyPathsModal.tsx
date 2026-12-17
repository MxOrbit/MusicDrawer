import { Button, Group, Stack, Text, Textarea } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { MotionModal as Modal } from '../../app/MotionModal';

interface CopyPathsModalProps {
  text: string | null;
  onClose: () => void;
}

export function CopyPathsModal({ text, onClose }: CopyPathsModalProps) {
  const { t } = useTranslation();
  return (
    <Modal
      opened={text !== null}
      onClose={onClose}
      title={t('copyModal.title')}
      closeButtonProps={{ 'aria-label': t('controls.closeDialog') }}
      size="lg"
      centered
    >
      <Stack gap="sm">
        <Text size="sm">{t('copyModal.description')}</Text>
        <Textarea
          label={t('copyModal.textLabel')}
          value={text ?? ''}
          readOnly
          autosize
          minRows={4}
          maxRows={14}
          data-autofocus
          onFocus={(event) => event.currentTarget.select()}
          styles={{ input: { fontFamily: 'var(--mantine-font-family-monospace)', fontSize: 'var(--mantine-font-size-xs)' } }}
        />
        <Group justify="flex-end">
          <Button onClick={onClose}>{t('copyModal.close')}</Button>
        </Group>
      </Stack>
    </Modal>
  );
}
