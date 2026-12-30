import type { ReactNode } from "react";

// Startup optimization: defer @pierre/diffs/react and Web Worker pool creation until
// a real CodeViewer or DiffViewer mounts, avoiding 4x 808KB worker heaps at app boot.
export function DiffsWorkerPoolProvider({ children }: { children: ReactNode }) {
  return <>{children}</>;
}
