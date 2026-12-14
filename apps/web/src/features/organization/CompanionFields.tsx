import { Checkbox, Radio, Stack } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import type { AttachmentPolicy } from '../../api/types';
import { AutomaticDecisionNotice } from './AutomaticDecisionNotice';

const ATTACHMENT_POLICIES = ['best', 'keep_all'] as const satisfies readonly AttachmentPolicy[];

export function UpdateCueField({ value = true, onChange }: { value?: boolean; onChange: (checked: boolean) => void }) {
  const { t } = useTranslation();
  return (
    <Checkbox
      label={t('fileOrganization.updateCue')}
      description={t('fileOrganization.updateCueHint')}
      checked={value}
      onChange={(event) => onChange(event.currentTarget.checked)}
    />
  );
}

export function AttachmentPolicyField({ value = 'best', onChange, showDecisionNotice = true }: {
  value?: AttachmentPolicy;
  onChange: (policy: AttachmentPolicy) => void;
  showDecisionNotice?: boolean;
}) {
  const { t } = useTranslation();
  return (
    <Stack gap="xs">
      <Radio.Group
        label={t('fileOrganization.attachmentPolicy')}
        description={t('fileOrganization.attachmentScope')}
        value={value}
        onChange={(policy) => {
          if (policy === 'best' || policy === 'keep_all') onChange(policy);
        }}
      >
        <Stack gap="xs" mt="xs">
          {ATTACHMENT_POLICIES.map((policy) => (
            <Radio
              key={policy}
              value={policy}
              label={t(`fileOrganization.policy.${policy}`)}
              description={t(`fileOrganization.policyHint.${policy}`)}
            />
          ))}
        </Stack>
      </Radio.Group>
      {showDecisionNotice ? <AutomaticDecisionNotice attachments={value === 'best'} /> : null}
    </Stack>
  );
}
