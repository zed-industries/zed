# Plano 13 — Agentes autônomos (rotinas)

Boards: página "24 · Agentes autônomos". Vira `design/asylum/plans/13-agentes-autonomos.md` e uma linha no README dos planos.
Antes de tudo: as duas linhas `> [!IMPORTANT]` no topo do README.md (regra do CLAUDE.md).

## Fase 0 — formato e aba só leitura
- `task_agents`: `TaskAgentTriggers` ganha `schedule: Vec<Schedule { cron, prompt }>`, `events: Vec<EventTrigger { on, repo, base, debounce }>` e `agents: Vec<String>`; `TaskAgent` ganha `limits: RoutineLimits`. Parse e escrita do frontmatter, com testes de ida e volta.
- Parser de cron próprio (5 campos, listas, intervalos e `*/n`) com `next_after(now)`, mais testes. Sem crate nova se der.
- Crate novo `agent_routines` (lib em `agent_routines.rs`): modelo `Routine`, `RoutineRun` e histórico em kvp `routine_runs`, no molde do `flows_view/history.rs`.
- Aba "Rotinas" no centro (agent_ui/routines_view.rs): lista ativas/pausadas, linha do tempo do dia e botão "Rodar agora".

## Fase 1 — agenda e execução
- `RoutineScheduler` global: tick por minuto com o timer do executor, fuso local, último tick salvo em kvp para achar execução perdida (regra `missed: skip | run_once`).
- Execução: worktree `rotina/<agente>-<hhmm>` quando `where: worktree`; thread por `create_thread_with_options` + `set_task_agent` + `send_and_wait_for_completion`; prompt da agenda vai junto das instruções.
- Aprovações: numa thread de rotina, tool com Risk::Write não abre modal; vira pedido pendente, o turno termina e o pedido aparece em "Precisa de você" (aprovar retoma a thread).
- Card "Quando rodar" + "Limites sem você" na aba Agentes › Geral; modal "Nova rotina" (dias, horários, prévia e cron).

## Fase 2 — eventos do GitHub
- Polling a cada 60 s pelo `repo_hosting`: PR com review pedido a mim, PR atualizado, CI falhou (`get_checks`), tag nova. Dedup por id+updated_at em kvp e `debounce` após o último push.
- Menu "Tipo de evento" no modal. ClickUp/arquivo ficam para a fase 5.

## Fase 3 — conversa entre agentes
- Tool `ask_agent { agent, question }`: thread filha só leitura do alvo (só agentes com `agents`/gatilho "Outro agente"), limite de turnos, profundidade 1 (o alvo não recebe a tool).
- Bloco recolhível "Perguntou ao /x" na thread, com link para a thread filha.

## Fase 4 — limites e avisos
- Execuções e tokens por dia (contados das threads), horário silencioso, fila de eventos ao bater limite, pausa global de 1 h.
- Chip "Rotinas" na status bar com popover; notificação do macOS só para pedido e erro; estados vazio/erro/perdida/limite.

## Fora deste plano
- Rodar com o app fechado (launchd), webhooks, ClickUp e arquivo como evento, modo "confiar".

## Cada fase termina com
- `cargo check` e `./script/clippy` limpos nos crates tocados, testes do cron, frontmatter, dedup e limites.
- Textos via `i18n::t!` (en + pt-BR); PNG do board ao lado do app para conferir.
- Commit por fase; push só quando você pedir (push em main gera release).
