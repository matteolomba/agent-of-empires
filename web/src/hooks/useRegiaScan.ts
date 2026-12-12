import { useCallback, useEffect, useRef, useState } from "react";

import { fetchRegiaScan } from "../lib/api";
import type { RegiaScanResponse } from "../lib/regiaBoard";

/**
 * Configuration scan of the served profile, plus a manual refresh.
 * The server returns paths and key names only; this hook never sees a value.
 */
export function useRegiaScan() {
  const [scan, setScan] = useState<RegiaScanResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const mounted = useRef(true);

  /** Reload the scan, keeping the previous findings visible while it runs. */
  const ricarica = useCallback(async () => {
    setLoading(true);
    const data = await fetchRegiaScan();
    if (!mounted.current) return;
    if (data) {
      setScan(data);
      setError(null);
    } else {
      setError("The configuration scan could not be loaded.");
    }
    setLoading(false);
  }, []);

  useEffect(() => {
    mounted.current = true;
    void ricarica();
    return () => {
      mounted.current = false;
    };
  }, [ricarica]);

  return { scan, loading, error, ricarica };
}
