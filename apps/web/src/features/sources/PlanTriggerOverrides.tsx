import { NativeSelect, SimpleGrid } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { stepModes, taskKind, type ModeOverrides, type StepDraft } from './form';
import classes from './SourcesPanel.module.css';

export function PlanTriggerOverrides({ steps, overrides, onChange }: {
  steps: readonly StepDraft[];
  overrides: ModeOverrides;
  onChange: (overrides: ModeOverrides) => void;
}) {
  const { t } = useTranslation();
  const configurableSteps = steps.flatMap((step, index) => {
    const modes = stepModes(step.task);
    return modes.length > 1 ? [{ step, position: index + 1, modes }] : [];
  });
  if (configurableSteps.length === 0) return null;

  return (
    <fieldset className={classes.overrides}>
      <legend>{t('plans.overrides')}</legend>
      <SimpleGrid cols={{ base: 1, xs: 2 }} spacing="xs">
        {configurableSteps.map(({ step, position, modes }) => (
          <NativeSelect key={step.id} label={t('plans.overrideLabel', { position, task: t(`jobKind.${taskKind(step.task)}`) })}
            value={overrides.find(({ step_id }) => step_id === step.id)?.mode ?? ''}
            onChange={(event) => {
              const mode = modes.find((value) => value === event.currentTarget.value);
              const next = overrides.filter(({ step_id }) => step_id !== step.id);
              if (mode) next.push({ step_id: step.id, mode });
              onChange(next);
            }}
            data={[
              { value: '', label: t('plans.inheritMode', { mode: t(`plans.modes.${step.mode}`) }) },
              ...modes.map((value) => ({ value, label: t(`plans.modes.${value}`) })),
            ]} />
        ))}
      </SimpleGrid>
    </fieldset>
  );
}
