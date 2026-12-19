# 15 · Agente: usar as docks sem abri-las

Board: página "26 · Agente" (`design/asylum/exports/26-agente-*.png`).

## Objetivo

O agente lê as opções de uma dock (conexões do Banco, coleções e ambientes da API, containers do
Docker, índices do Elastic) sem a dock aberta e só pede confirmação para abrir a dock já no item
escolhido e rodar. Hoje as ferramentas do Banco e do Elastic falham se o painel não foi aberto e
conectado à mão (`database_client/src/agent_toolkit.rs` `panel_for`, `elastic/src/agent_toolkit.rs`
`session_for`); a API já lê do disco e o Docker já abre a própria dock.

## Decisões

- Leitura abre a dock sem perguntar; escrita pede confirmação no card de dock.
- Escrita em produção é `AlwaysConfirm`: sem "Só desta vez"/"Sempre", botão vermelho.
- A conexão usada por último (KVP `last_used_key`) vem selecionada.
- Dock desativada (`agent_toolkits`) não aparece de jeito nenhum para o agente: nem ferramenta, nem
  texto de prompt, nem sugestão.

## Fases

1. **Identidade do agente.** `agent_mark` em `ui` (squircle violeta com dois olhos, 16/24/40/72) e
   o anel de estado (pronto, pensando, aguardando você, usando dock com selo). Usar no topo da
   thread, nas mensagens do agente e na Central.
2. **Banco sem dock.** Ferramenta `database_connections` (Read: lista `.asylum/db/connections.json`
   e as do perfil, com a última usada) e o caminho de abrir: `add_panel` se faltar, `connect`,
   esperar `Connected`, então rodar. `database_query` passa a aceitar `connection` e abre a dock
   sozinho em leitura.
3. **Elastic, API e Docker no mesmo formato.** Elastic igual ao Banco; API abre o painel no request
   ao enviar; Docker já abre.
4. **Card de dock na thread.** Redesenho do card de permissão das ferramentas de toolkit
   (`thread_view.rs` `render_generic_permission_card` / `render_permission_buttons*`): ícone da dock,
   frase, pill de risco, opções escolhíveis, prévia (SQL/request), "Só desta vez", Negar e primário
   claro. Resultado do Banco em tabela com "Abrir no Banco".
5. **Docks com abas quando o agente usa.** Board "Agente — Docks com abas (agente usando)"
   (`26-agente-docks-abas.png`). A aba da dock em uso ganha a marca do agente no ícone, borda e
   brilho violeta; esperando confirmação, ponto e borda âmbar. Dock fechada: a aba aparece sozinha
   enquanto o agente usa e some 30 s depois que ele termina, se você não abriu. Dentro da dock, faixa
   "o que o agente está fazendo" com "Ver na thread" (ou "Parar" em ação longa), e o item dele
   (aba de SQL, request, container) leva a marca. Banco, API e Docker redesenhados no padrão da
   Plataforma (cabeçalho do recurso, sub-abas, prévia, resultado).
6. **Telas do Banco, API e Docker no padrão da Plataforma.** Board "Agente — Telas das docks
   (agente usando)" (`26-agente-tela-banco.png`, `-api.png`, `-docker.png`). Cada uma vira uma ilha
   com navegação à esquerda (esquema e queries salvas; coleção e ambiente; compose) e área de trabalho
   à direita (editor + resultado com Resultado/Plano/Histórico; request com Params/Headers/Body/Auth/
   Scripts + resposta com Corpo/Headers/Timeline; tabela de containers + logs e "saúde" do container).
   Agente usando: faixa violeta no topo (o que faz, detalhe, Parar, Ver na thread), aba/sub-aba/linha
   tocada com a marca, SQL escrito pelo agente com comentário de origem, linha do container em ação
   destacada. A thread do agente fica na ilha da direita com "Usando o <dock> · <item>" no topo.
