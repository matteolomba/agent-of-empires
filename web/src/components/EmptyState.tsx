import { BUTTON_SECONDARY_SM } from "../lib/surfaces";

interface Props {
  titolo: string;
  dettaglio?: string;
  onRetry?: () => void;
}

/** One section's empty or failed state, with an optional retry. */
export function EmptyState({ titolo, dettaglio, onRetry }: Props) {
  return (
    <div className="flex flex-col items-center gap-2 px-4 py-8 text-center">
      <p className="text-sm text-text-secondary">{titolo}</p>
      {dettaglio && <p className="text-meta text-text-dim">{dettaglio}</p>}
      {onRetry && (
        <button type="button" className={BUTTON_SECONDARY_SM} onClick={onRetry}>
          Retry
        </button>
      )}
    </div>
  );
}
