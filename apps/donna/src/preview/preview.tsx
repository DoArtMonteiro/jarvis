// Development preview: the real app against a scripted, in-browser stand-in
// for the Tauri commands, so each screen can be seen and screenshotted with
// `npm run dev` and /preview.html?s=<scenario>. Every value below is a fixture
// and nothing here is part of the production build: vite builds index.html, and
// scripts/check-dist.mjs fails the build if any of it gets in.

import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import type {
  ApprovalView,
  ConversationSummary,
  ConversationView,
  HealthReport,
  InferenceView,
  JobView,
  StatusEvent,
} from "../lib/types";

const scenario = new URLSearchParams(location.search).get("s") ?? "home";
const ago = (ms: number) => new Date(Date.now() - ms).toISOString();

const inference: InferenceView = {
  state: scenario === "paused" ? "paused_for_game" : "ready",
  profile: "primary",
  model: "Qwen3-8B-Instruct-Q4_K_M.gguf",
  model_sha256: "0".repeat(64),
  context_size: 8192,
  gpu_layers: 99,
  last_error: null,
  load_ms: 4200,
  last_stats: { prompt_tokens: 412, completion_tokens: 188, first_token_ms: 310, tokens_per_second_x10: 512 },
  retention_days: 30,
  warmup_tokens_per_second_x10: 540,
  slow: false,
};

const health: HealthReport = {
  ok: true,
  core_version: "0.7.0",
  rpc_protocol: 3,
  uptime_ms: 3 * 3600_000 + 12 * 60_000,
  governor:
    scenario === "paused"
      ? { state: "held", reason: "game", process: "cs2.exe", held_ms: 14 * 60_000, overdue: false }
      : { state: "open", reason: null, process: null, held_ms: null, overdue: false },
  queued_jobs: scenario === "paused" ? 1 : 0,
  pending_approvals: scenario === "empty" ? 0 : 1,
};

const approvals: ApprovalView[] =
  scenario === "empty"
    ? []
    : [
        {
          approval_id: "ap-1",
          status: "pending",
          task_id: "task-1",
          job_id: "job-2",
          request_id: "req-1",
          tool: "desktop_write_clipboard_text",
          capabilities: ["desktop.clipboard.write"],
          arguments: { text: "Reunião com a equipa de produto adiada para quinta-feira, às 15h00." },
          fingerprint: "sha256:9f2c4e1ab07d3355",
          requested_at: ago(40_000),
          expires_at: new Date(Date.now() + 260_000).toISOString(),
          expires_in_ms: 260_000,
        },
      ];

const conversations: ConversationSummary[] =
  scenario === "empty"
    ? []
    : [
        { conversation_id: "c1", title: "Resumo da semana", created_at: ago(7200_000), updated_at: ago(900_000), message_count: 4, snippet: null },
        { conversation_id: "c2", title: "Plano para a apresentação de sexta", created_at: ago(86_400_000), updated_at: ago(80_000_000), message_count: 6, snippet: null },
        { conversation_id: "c3", title: "Rever o contrato de arrendamento", created_at: ago(3 * 86_400_000), updated_at: ago(2 * 86_400_000), message_count: 2, snippet: null },
      ];

const conversation: ConversationView = {
  conversation_id: "c1",
  title: "Resumo da semana",
  created_at: ago(7200_000),
  updated_at: ago(900_000),
  messages: [
    { message_id: "m1", role: "user", content: "O que ficou pendente esta semana?", status: "complete", created_at: ago(1000_000), stats: null, proposal: null },
    {
      message_id: "m2",
      role: "assistant",
      content:
        "Três coisas, por ordem de urgência:\n\n1. **A proposta para o cliente** — falta a secção de preços.\n2. A revisão do contrato, que prometeste até quinta.\n3. Marcar a reunião de equipa.\n\nQueres que comece pela proposta?",
      status: "complete",
      created_at: ago(990_000),
      stats: { prompt_tokens: 380, completion_tokens: 92, first_token_ms: 290, tokens_per_second_x10: 512 },
      proposal: null,
    },
    { message_id: "m3", role: "user", content: "Sim. E copia o aviso da reunião para eu colar no Slack.", status: "complete", created_at: ago(960_000), stats: null, proposal: null },
    {
      message_id: "m4",
      role: "assistant",
      content: "Feito o rascunho. Antes de copiar, preciso da tua aprovação:",
      status: "complete",
      created_at: ago(950_000),
      stats: { prompt_tokens: 520, completion_tokens: 40, first_token_ms: 270, tokens_per_second_x10: 498 },
      proposal: "Reunião com a equipa de produto adiada para quinta-feira, às 15h00.",
    },
  ],
};

const jobs: JobView[] = [
  { job_id: "job-2", status: "queued", goal: "Copiar o aviso da reunião", summary: null, submitted_at: ago(40_000), updated_at: ago(40_000) },
  { job_id: "job-1", status: "completed", goal: "Copiar a morada do escritório", summary: "Copiado.", submitted_at: ago(86_400_000), updated_at: ago(86_390_000) },
];

const status: StatusEvent =
  scenario === "offline"
    ? { core: "unreachable", error: { kind: "unreachable", message: "fixture" }, health: null, inference: null, inference_error: null, voice: null }
    : { core: "ok", error: null, health, inference, inference_error: null, voice: null };

// Marks the page as the fixture preview; scripts/check-dist.mjs fails the
// production build if this string is ever bundled.
document.documentElement.dataset.preview = "donna-preview-fixture";
(globalThis as { isTauri?: boolean }).isTauri = true;
mockWindows("main");
mockIPC(
  (cmd) => {
    switch (cmd) {
      case "app_info":
        return { config_path: "config.toml", core_exe: null, started_by_app: true, app_version: "0.1.0" };
      case "list_conversations":
        return conversations;
      case "get_conversation":
        return conversation;
      case "list_approvals":
        return approvals;
      case "list_jobs":
        return jobs;
      case "chat_send":
        return { conversation_id: "c1", user_message_id: "u-new", turn_id: "t-new" };
      default:
        return null;
    }
  },
  { shouldMockEvents: true },
);

async function boot(): Promise<void> {
  await import("../main");
  const store = await import("../lib/store");
  // Let start() subscribe before the first status event.
  await new Promise((r) => setTimeout(r, 50));
  await emit("status", status);
  if (scenario === "offline") {
    // A second failure is needed before the app leaves "ok"; send it at once.
    await emit("status", status);
  }
  await emit("approvals", { approvals });
  const view = new URLSearchParams(location.search).get("v");
  if (scenario === "chat" || scenario === "thinking" || view === "chat") {
    await store.openConversation("c1");
  }
  if (scenario === "thinking") {
    store.setState({ streaming: { turnId: "t-new", text: "" } });
  }
  if (view && view !== "chat") store.goTo(view as (typeof store.SCREENS)[number]);
}

void boot();
