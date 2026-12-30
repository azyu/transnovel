import { Button } from '../common/Button';
import { useUIStore } from '../../stores/uiStore';
import { useSettingsMessages } from './useSettingsMessages';

interface LoadFailureProps {
  title: string;
  detail: string;
  isRetrying: boolean;
  onRetry: () => void;
}

/** Says why a settings screen is locked after a failed load, with a retry. */
export const LoadFailure: React.FC<LoadFailureProps> = ({ title, detail, isRetrying, onRetry }) => {
  const isDark = useUIStore((state) => state.theme) === 'dark';
  const labels = useSettingsMessages().load;

  return (
    <div
      role="alert"
      className={`flex flex-wrap items-center justify-between gap-3 rounded-xl border px-4 py-3 text-sm ${
        isDark ? 'border-rose-500/30 bg-rose-500/10 text-rose-200' : 'border-rose-300 bg-rose-50 text-rose-900'
      }`}
    >
      <div className="min-w-0">
        <p className="font-medium break-words">{detail ? `${title} (${detail})` : title}</p>
        <p className="mt-1">{labels.locked}</p>
      </div>
      <Button variant="secondary" size="sm" onClick={onRetry} isLoading={isRetrying}>
        {labels.retry}
      </Button>
    </div>
  );
};
