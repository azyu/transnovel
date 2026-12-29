import { Button } from '../common/Button';
import { useAutosaveStore, type AutosaveOwner } from '../../stores/autosaveStore';
import { useUIStore } from '../../stores/uiStore';
import { useSettingsMessages } from './useSettingsMessages';

interface AutosaveStatusProps {
  owner: AutosaveOwner;
  onRetry: () => void;
}

/** Shows whether the edits of a settings screen are stored, with a retry after a failed save. */
export const AutosaveStatus: React.FC<AutosaveStatusProps> = ({ owner, onRetry }) => {
  const status = useAutosaveStore((state) => state.status[owner]);
  const isDark = useUIStore((state) => state.theme) === 'dark';
  const labels = useSettingsMessages().autosave;
  const failed = status === 'failed';
  const color = failed
    ? isDark ? 'text-amber-400' : 'text-amber-600'
    : isDark ? 'text-slate-400' : 'text-slate-500';

  return (
    <div className="flex items-center gap-3 shrink-0">
      <p role="status" data-autosave={status} className={`text-xs ${color}`}>
        {status === 'idle' ? '' : labels[status]}
      </p>
      {failed && (
        <Button variant="secondary" size="sm" onClick={onRetry}>
          {labels.retry}
        </Button>
      )}
    </div>
  );
};
