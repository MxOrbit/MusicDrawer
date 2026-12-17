import { Tabs } from '@mantine/core';
import { useTranslation } from 'react-i18next';
import { useNavigate, useSearchParams } from 'react-router';
import { MotionFade } from '../../app/MotionFade';
import { RulesPanel } from '../rules/RulesPanel';
import { SourcesPanel } from '../sources/SourcesPanel';
import classes from './Page.module.css';

export function AutomationPage() {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const [params, setParams] = useSearchParams();
  const tab = params.get('tab') === 'rules' ? 'rules' : 'directories';

  function selectTab(value: string | null) {
    if (value === null || value === tab) return;
    const next = new URLSearchParams(params);
    if (value === 'rules') {
      next.set('tab', 'rules');
      for (const key of ['directory', 'plan', 'step']) next.delete(key);
    } else next.delete('tab');
    setParams(next, { preventScrollReset: true });
  }

  return (
    <div className={classes.page}>
      <Tabs value={tab} onChange={selectTab} keepMounted={false}>
        <Tabs.List aria-label={t('nav.sources')} mb="sm">
          <Tabs.Tab value="directories">{t('rules.directories')}</Tabs.Tab>
          <Tabs.Tab value="rules">{t('rules.title')}</Tabs.Tab>
        </Tabs.List>
        <Tabs.Panel value="directories">
          <MotionFade><SourcesPanel onJobStarted={(job) => navigate(`/jobs/${encodeURIComponent(job.id)}`)} /></MotionFade>
        </Tabs.Panel>
        <Tabs.Panel value="rules">
          <MotionFade><RulesPanel /></MotionFade>
        </Tabs.Panel>
      </Tabs>
    </div>
  );
}
