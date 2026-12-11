export type TerminalPathInsertionResult = "inserted" | "unsupported" | "stale" | "invalid" | "failed";

export type InsertTerminalPath = (path: string) => Promise<TerminalPathInsertionResult>;

interface TerminalPathInsertionSession {
  sessionId: string;
  bracketedPasteReady: boolean;
  focus: () => void;
}

interface TerminalPathInsertionEndpoint {
  current: () => TerminalPathInsertionSession | null;
  write: (sessionId: string, data: string) => Promise<void>;
}

// The menu explicitly offers a POSIX Shell token. Do not guess remote shell
// syntax or inject raw terminal input when bracketed paste is unavailable.
function toPosixPathToken(path: string) {
  if (!path.startsWith("/") || /[\p{Cc}\u2028\u2029]/u.test(path)) return null;
  return "'" + path.replace(/'/g, "'\"'\"'") + "'";
}

export function createTerminalPathInsertionRegistry() {
  const endpoints = new Map<string, TerminalPathInsertionEndpoint>();
  return {
    register(tabId: string, endpoint: TerminalPathInsertionEndpoint) {
      endpoints.set(tabId, endpoint);
      return () => {
        if (endpoints.get(tabId) === endpoint) endpoints.delete(tabId);
      };
    },
    capture(tabId: string): InsertTerminalPath | null {
      const endpoint = endpoints.get(tabId);
      const capturedSessionId = endpoint?.current()?.sessionId;
      if (!endpoint || !capturedSessionId) return null;

      return async (path) => {
        const token = toPosixPathToken(path);
        if (token === null) return "invalid";

        const current = endpoint.current();
        if (endpoints.get(tabId) !== endpoint || current?.sessionId !== capturedSessionId) return "stale";
        if (!current.bracketedPasteReady) return "unsupported";

        try {
          // Do not call Terminal.paste: its onData is deliberate user input
          // and participates in workspace Live / MultiExec fanout.
          await endpoint.write(capturedSessionId, "\x1b[200~" + token + "\x1b[201~");
        } catch {
          return "failed";
        }
        if (endpoints.get(tabId) === endpoint && endpoint.current()?.sessionId === capturedSessionId) {
          current.focus();
        }
        return "inserted";
      };
    },
  };
}

export const terminalPathInsertion = createTerminalPathInsertionRegistry();
