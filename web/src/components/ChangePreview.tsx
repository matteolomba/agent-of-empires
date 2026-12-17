import { useEffect, useState } from "react";
import ReactMarkdown from "react-markdown";

import { fetchRegiaChangeFile, regiaChangeFileUrl } from "../lib/api";
import { CARD } from "../lib/surfaces";

interface Props {
  progetto: string;
  change: string;
  onClose: () => void;
}

type Reply = { text: string; contentType: string } | null;

/**
 * The change preview: the plan page in a sandboxed frame (scripts may run,
 * the dashboard origin is out of reach), every other change file as rendered
 * markdown, never as raw HTML.
 */
export function ChangePreview({ progetto, change, onClose }: Props) {
  // The answer is stored with the change it belongs to, so a change opens on
  // "loading" without resetting state from inside the effect.
  const key = `${progetto}\u0000${change}`;
  const [loaded, setLoaded] = useState<{ key: string; reply: Reply } | null>(null);

  useEffect(() => {
    let vivo = true;
    void fetchRegiaChangeFile(progetto, change).then((reply) => {
      if (vivo) setLoaded({ key, reply });
    });
    return () => {
      vivo = false;
    };
  }, [progetto, change, key]);

  const reply = loaded?.key === key ? loaded.reply : undefined;
  const html = reply?.contentType.startsWith("text/html") ?? false;

  return (
    <section className={`${CARD} py-3`} aria-label={`Preview of ${change}`}>
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-meta font-semibold uppercase tracking-[0.06em] text-text-dim">{change}</span>
        <button
          type="button"
          onClick={onClose}
          className="ml-auto cursor-pointer text-meta text-text-secondary hover:text-text-primary"
        >
          Close
        </button>
      </div>
      {reply === null ? (
        <p className="mt-2 text-meta text-status-error">The files of {change} could not be read.</p>
      ) : reply === undefined ? (
        <p className="mt-2 text-meta text-text-dim">Loading…</p>
      ) : html ? (
        <iframe
          title={`Plan of ${change}`}
          src={regiaChangeFileUrl(progetto, change)}
          sandbox="allow-scripts"
          className="mt-2 h-[60vh] w-full rounded border border-surface-700/50 bg-surface-900"
        />
      ) : (
        <div className="mt-2 max-h-[60vh] overflow-auto text-meta text-text-secondary">
          <ReactMarkdown>{reply.text}</ReactMarkdown>
        </div>
      )}
    </section>
  );
}
