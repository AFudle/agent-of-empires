import { useSyncExternalStore } from "react";
import { fetchAcpAgents, fetchAgents, type AcpAgentInfo } from "./api";
import type { AgentInfo } from "./types";

const NONE: ReadonlyMap<string, string> = new Map();
let toolNames = NONE;
let acpNames = NONE;
// Both orders are stored, as `useSyncExternalStore` needs stable snapshots.
let toolFirst = NONE;
let acpFirst = NONE;
let requested = false;
let requestedAcp = false;
const listeners = new Set<() => void>();

function publish() {
  toolFirst = new Map([...acpNames, ...toolNames]);
  acpFirst = new Map([...toolNames, ...acpNames]);
  listeners.forEach((l) => l());
}

/** Replaces the names with the server's `display_name`s; an empty list is ignored. */
export function setAgentNames(agents: AgentInfo[]) {
  if (agents.length === 0) return;
  // A Map, so custom registry keys such as `constructor` never hit Object.prototype.
  toolNames = new Map(agents.map((a) => [a.name, a.display_name]));
  publish();
}

/** Replaces the ACP names, by id and alias; a list naming nothing is ignored, as an older Daemon sends. */
export function setAcpAgentNames(agents: AcpAgentInfo[]) {
  const named = agents.flatMap((a) => (a.display_name ? [{ ...a, display_name: a.display_name }] : []));
  if (named.length === 0) return;
  // Later pairs win, so an entry's own id beats another's alias.
  acpNames = new Map([
    ...named.flatMap((a) => (a.aliases ?? []).map((id) => [id, a.display_name] as const)),
    ...named.map((a) => [a.name, a.display_name] as const),
  ]);
  publish();
}

function loadAcp() {
  if (requestedAcp) return;
  requestedAcp = true;
  fetchAcpAgents().then((agents) => {
    requestedAcp = agents.length > 0;
    setAcpAgentNames(agents);
  });
}

export function reloadAcpAgentNames() {
  requestedAcp = false;
  loadAcp();
}

function load() {
  loadAcp();
  if (requested) return;
  requested = true;
  fetchAgents().then((agents) => {
    if (agents) setAgentNames(agents);
    requested = !!agents?.length;
  });
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  load();
  return () => void listeners.delete(listener);
}

// A failed first load is retried once connectivity returns, while a component still waits on a name.
if (typeof window !== "undefined") {
  window.addEventListener("online", () => listeners.size > 0 && load());
}

/** How copy names an Agent: the server's name, else the registry id. */
export function resolveAgentDisplayName(agent: string | null | undefined, known: ReadonlyMap<string, string>): string {
  if (!agent) return "the Agent";
  return known.get(agent) ?? agent;
}

function useNames(snapshot: () => ReadonlyMap<string, string>): (agent: string | null | undefined) => string {
  const known = useSyncExternalStore(subscribe, snapshot);
  return (agent) => resolveAgentDisplayName(agent, known);
}

/** A resolver for a Session's tool that re-renders its component once the server's names arrive. */
export function useAgentDisplayNames() {
  return useNames(() => toolFirst);
}

/** Like `useAgentDisplayNames`, for an ACP registry id. */
export function useAcpAgentNames() {
  return useNames(() => acpFirst);
}
