// Tool-call card dispatch: picks the purpose-built card for each call.

import type { ReactNode } from "react";

import type { ActivityRow, ToolCall } from "../../lib/acpTypes";
import { useAgentProfile } from "../../lib/agentProfileContext";
import type { AgentProfile, CardKind } from "../../lib/agentProfile";
import { classifyMcp } from "../../lib/mcpClassify";
import { parseJsonObject } from "../../lib/acpArgs";
import { classifyMemory } from "../../lib/memoryClassify";
import { reclassifyBash } from "../../lib/toolReclassify";
import {
  DeleteToolCard,
  EditToolCard,
  ExecuteToolCard,
  FetchToolCard,
  GenericToolCard,
  ReadToolCard,
  SearchToolCard,
  ThinkToolCard,
} from "./CoreToolCards";
import {
  MemoryCard,
  MemoryRecallCard,
  McpToolCard,
  SkillToolCard,
  PresentedToolCard,
  WorkflowToolCard,
  classifySkill,
  classifyWorkflow,
} from "./NamedToolCards";
import { useSubagentFor } from "./backgroundAgentsContext";
import { SubagentCard } from "./GroupToolCards";
import { classifyTodoWrite, TodoUpdateCard } from "./TodoCards";
import { isAcpBookkeepingKey, statusFor } from "./ToolCardChrome";
import { ToolIdProvider } from "./ToolExpansion";
import { ToolOutputMedia } from "./ToolOutputMedia";

interface Props {
  tool: ToolCall;
  result?: ActivityRow;
  /** Inside a SubagentCard, so never the child's own launch card. */
  nested?: boolean;
}

export function ToolCard({ tool, result, nested }: Props) {
  const profile = useAgentProfile();
  // A child's launch card, however the transcript folded it, shows its roster state.
  const hasRecord = useSubagentFor(tool.id) !== undefined;
  const delegated = hasRecord && !nested && !classifyWorkflow(tool, profile);
  const card = delegated ? (
    <SubagentCard tool={tool} result={result} children={[]} />
  ) : (
    renderToolCard(tool, result, profile)
  );
  // The read card shows its own output media inside its body.
  const content =
    result?.output?.length && card.type !== ReadToolCard ? (
      <>
        {card}
        <ToolOutputMedia blocks={result.output} />
      </>
    ) : (
      card
    );
  return <ToolIdProvider id={tool.id}>{content}</ToolIdProvider>;
}

const KIND_CARDS: Record<string, (props: { tool: ToolCall; result?: ActivityRow }) => ReactNode> = {
  execute: ExecuteToolCard,
  read: ReadToolCard,
  edit: EditToolCard,
  delete: DeleteToolCard,
  fetch: FetchToolCard,
  // A failed think has nothing to show but its error, which only the generic card renders.
  think: (props) => (statusFor(props.result) === "err" ? <GenericToolCard {...props} /> : <ThinkToolCard {...props} />),
};

function renderToolCard(tool: ToolCall, result: ActivityRow | undefined, profile: AgentProfile) {
  // Structured recall wins over the path-sniffing memory classifier.
  if (tool.memory_recall) return <MemoryRecallCard tool={tool} result={result} />;
  const memory = classifyMemory(tool, profile);
  if (memory.isMemory) return <MemoryCard tool={tool} result={result} hit={memory} />;
  const mcp = classifyMcp(tool, profile);
  if (mcp.isMcp) return <McpToolCard tool={tool} result={result} server={mcp.server} verb={mcp.verb} />;
  if (profile.skills) {
    const skill = classifySkill(tool, profile);
    if (skill.isSkill) return <SkillToolCard tool={tool} result={result} skillName={skill.name} />;
  }
  const todos = classifyTodoWrite(tool, profile);
  if (todos.isTodoWrite) return <TodoUpdateCard tool={tool} result={result} todos={todos.todos} />;
  if (classifyWorkflow(tool, profile)) return <WorkflowToolCard tool={tool} result={result} />;
  const header = tool.tool_presentation;
  const headed = Boolean(header && (header.icon || header.label || header.primary || header.chips?.length));
  const untargeted = lacksTarget(tool);
  if (header && (tool.kind === "other" || (headed && (untargeted || !Object.hasOwn(BODY_KINDS, tool.kind))))) {
    return <PresentedToolCard tool={tool} result={result} />;
  }
  if (untargeted && tool.tool_name) return <GenericToolCard tool={tool} result={result} />;
  // The search card does not show the command, so a header that hides it keeps the bash card.
  const { kind, provenance } = headed ? { kind: tool.kind, provenance: null } : reclassifyBash(tool);
  const effectiveKind = resolveEffectiveKind(tool, kind, profile);
  if (effectiveKind === "search") return <SearchToolCard tool={tool} result={result} provenance={provenance} />;
  const Card = Object.hasOwn(KIND_CARDS, effectiveKind) ? KIND_CARDS[effectiveKind]! : GenericToolCard;
  return <Card tool={tool} result={result} />;
}

/** Kinds whose card keeps its own body under a header. */
const BODY_KINDS: Record<string, true> = {
  execute: true,
  read: true,
  edit: true,
  delete: true,
  search: true,
  fetch: true,
};

/** Input that says what an `execute` or `fetch` call ran, and input that only qualifies it. */
const KIND_INPUT: Record<string, { target: string[]; context: string[] }> = {
  execute: { target: ["command", "cmd", "args"], context: ["cwd", "description", "timeout"] },
  fetch: { target: ["url", "uri", "endpoint"], context: [] },
};

/** Whether a call has input its kind's card cannot show: an `execute` with no command, a `fetch` with
 *  no URL. Mirrors `own_tool_name` in the TUI's render.rs. */
function lacksTarget(tool: ToolCall): boolean {
  const input = Object.hasOwn(KIND_INPUT, tool.kind) ? KIND_INPUT[tool.kind] : undefined;
  if (!input) return false;
  const keys = Object.keys(parseJsonObject(tool.args_preview) ?? {}).filter((k) => !isAcpBookkeepingKey(k));
  return keys.some((k) => !input.context.includes(k)) && !keys.some((k) => input.target.includes(k));
}

/** Trust a concrete ACP kind; otherwise map the tool name through the profile's
 *  aliases (codex `shell`, gemini `run_shell_command`, ...). */
function resolveEffectiveKind(tool: ToolCall, reclassifiedKind: string, profile: AgentProfile): string {
  if (reclassifiedKind === "think" || Object.hasOwn(BODY_KINDS, reclassifiedKind)) return reclassifiedKind;
  const name = tool.name?.trim() ?? "";
  if (!name) return reclassifiedKind;
  for (const [card, aliases] of Object.entries(profile.card_aliases) as [CardKind, string[]][]) {
    if (aliases.includes(name)) return card;
  }
  return reclassifiedKind;
}
