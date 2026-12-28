import { createContext, useContext } from "react";
import { useAgentDisplayNames } from "./agentDisplayName";

/** The open Session's `acp_agent` and the Daemon's name for what it runs, under that Session's own config. */
export const SessionAgentNameContext = createContext<{ agent: string | null; name?: string }>({ agent: null });

/** The Daemon's name for `agent`, if it is the one the Session row names. */
export function useOwnAgentName() {
  const own = useContext(SessionAgentNameContext);
  return (agent: string | null | undefined) => (agent && agent === own.agent ? own.name : undefined);
}

/** `useAgentDisplayNames`, preferring the Session's own name. */
export function useSessionAgentNames() {
  const ownName = useOwnAgentName();
  const agentName = useAgentDisplayNames();
  return (agent: string | null | undefined) => ownName(agent) ?? agentName(agent);
}
