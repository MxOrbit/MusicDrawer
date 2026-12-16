import { Navigate, Route, Routes } from 'react-router';
import { AlbumPage } from '../features/library/AlbumPage';
import { ListenerPage } from '../features/listeners/ListenerPage';
import { AutomationPage } from '../features/pages/AutomationPage';
import { HistoryPage } from '../features/pages/HistoryPage';
import { JobPage } from '../features/pages/JobPage';
import { LibraryPage } from '../features/pages/LibraryPage';
import { Shell } from '../features/shell/Shell';

export function App() {
  return (
    <Routes>
      <Route element={<Shell />}>
        <Route index element={<LibraryPage />} />
        <Route path="albums/:trackId" element={<AlbumPage />} />
        <Route path="jobs" element={<HistoryPage />} />
        <Route path="jobs/:id" element={<JobPage />} />
        <Route path="automation" element={<AutomationPage />} />
        <Route path="automation/listeners/:sourceId" element={<ListenerPage />} />
        <Route path="*" element={<Navigate to="/" replace />} />
      </Route>
    </Routes>
  );
}
