import { useCallback, useSyncExternalStore } from "react";
import { fetchAcpAgents, fetchAgents, type AcpAgentInfo } from "./api";
import type { AgentInfo } from "./types";

const NONE: ReadonlyMap<string, string> = new Map();
// ACP names follow a Session's config, so they are kept by Session id; this key is the served profile's set.
const APP = "";
let toolNames = NONE;
const acpNames = new Map<string, ReadonlyMap<string, string>>();
// Merged ahead of time, as `useSyncExternalStore` needs stable snapshots.
let toolFirst = NONE;
const acpFirst = new Map<string, ReadonlyMap<string, string>>();
let requested = false;
const requestedAcp = new Set<string>();
// Each listener with the Session whose names it waits on.
const listeners = new Map<() => void, string>();

function publish() {
  toolFirst = new Map([...(acpNames.get(APP) ?? []), ...toolNames]);
  acpNames.forEach((names, key) => acpFirst.set(key, new Map([...toolNames, ...names])));
  listeners.forEach((_, l) => l());
}

/** Replaces the names with the server's `display_name`s; an empty list is ignored. */
export function setAgentNames(agents: AgentInfo[]) {
  if (agents.length === 0) return;
  // A Map, so custom registry keys such as `constructor` never hit Object.prototype.
  toolNames = new Map(agents.map((a) => [a.name, a.display_name]));
  publish();
}

/** Replaces the ACP names, by id and alias; a list naming nothing is ignored, as an older Daemon sends. */
export function setAcpAgentNames(agents: AcpAgentInfo[], sessionId = APP) {
  const named = agents.flatMap((a) => (a.display_name ? [{ ...a, display_name: a.display_name }] : []));
  if (named.length === 0) return;
  // Later pairs win, so an entry's own id beats another's alias.
  acpNames.set(
    sessionId,
    new Map([
      ...named.flatMap((a) => (a.aliases ?? []).map((id) => [id, a.display_name] as const)),
      ...named.map((a) => [a.name, a.display_name] as const),
    ]),
  );
  publish();
}

function loadAcp(sessionId: string) {
  if (requestedAcp.has(sessionId)) return;
  requestedAcp.add(sessionId);
  fetchAcpAgents(sessionId).then((agents) => {
    if (agents.length === 0) requestedAcp.delete(sessionId);
    setAcpAgentNames(agents, sessionId);
  });
}

export function reloadAcpAgentNames() {
  requestedAcp.delete(APP);
  loadAcp(APP);
}

function load(sessionId: string) {
  loadAcp(sessionId);
  if (requested) return;
  requested = true;
  fetchAgents().then((agents) => {
    if (agents) setAgentNames(agents);
    requested = !!agents?.length;
  });
}

// A failed first load is retried once connectivity returns, while a component still waits on a name.
if (typeof window !== "undefined") {
  window.addEventListener("online", () => new Set(listeners.values()).forEach(load));
}

/** How copy names an Agent: the server's name, else the registry id. */
export function resolveAgentDisplayName(agent: string | null | undefined, known: ReadonlyMap<string, string>): string {
  if (!agent) return "the Agent";
  return known.get(agent) ?? agent;
}

function useNames(
  sessionId: string,
  snapshot: () => ReadonlyMap<string, string>,
): (agent: string | null | undefined) => string {
  const subscribe = useCallback(
    (listener: () => void) => {
      listeners.set(listener, sessionId);
      load(sessionId);
      return () => void listeners.delete(listener);
    },
    [sessionId],
  );
  const known = useSyncExternalStore(subscribe, snapshot);
  return (agent) => resolveAgentDisplayName(agent, known);
}

/** A resolver for a Session's tool that re-renders its component once the server's names arrive. */
export function useAgentDisplayNames() {
  return useNames(APP, () => toolFirst);
}

/** Like `useAgentDisplayNames`, for an ACP registry id, as `sessionId`'s config names it. */
export function useAcpAgentNames(sessionId = APP) {
  return useNames(sessionId, () => acpFirst.get(sessionId) ?? toolNames);
}
