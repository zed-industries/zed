# Ferramentas do OpenPencil

Há dois jeitos de mexer no `Asylum.fig`, com o mesmo conjunto de ferramentas: as do MCP `open-pencil` (falam com o app aberto) e o CLI `npx -y @open-pencil/cli` (o mesmo `tool call`, sem app, direto no arquivo). Tudo abaixo foi testado com a v0.16.0.

## Sumário
- Qual caminho usar
- CLI headless e suas armadilhas
- JSX do `render`
- Plugin API no `eval`
- Fontes
- Armadilhas do JSX
- Ferramentas mais úteis

## Qual caminho usar

O `Asylum.fig` tem ~70 mil nós. Os dois caminhos funcionam, cada um com limites:

| | App (MCP `open-pencil`) | CLI headless |
|---|---|---|
| Fontes | as do macOS: renderiza Bear Sans UI | não renderiza Bear Sans UI (o texto sai em branco no PNG) |
| Conferir visualmente | sim (`export_image`) | só para o que não usa Bear Sans |
| Escrever | `render` (com `parent_id`/`replace_id`), `clone_node`, `reparent_node`, `node_move`, `batch_update`, `delete_node`, `save_file` | tudo, incluindo `eval` com a Plugin API |
| Bloqueado | `update_node`, `set_text` e outras edições "atômicas" (acima de 10 mil nós o app recusa) | nada |

Regra prática:
1. `list_documents`. Se o arquivo estiver aberto no app, desenhe pelo app com `render`: tela nova é JSX novo ou clone de board existente + `render` com `replace_id` nas partes que mudam. Use `batch_update` para renomear e `node_move` para posicionar.
2. Precisa de `eval`, troca em massa ou editar texto de nó existente? Feche a aba no app (`close_file`, sem salvar se não houver nada pendente), faça pelo CLI numa cópia, copie de volta e reabra com `open_file`. Nunca escreva pelo CLI num arquivo aberto no app: o próximo salvamento do app sobrescreve.
3. Confira sempre pelo app (`export_image`), porque só ele desenha a fonte da interface.

Armadilhas do app:
- **Páginas carregam sob demanda.** `get_components` e `<Instance of="…">` só acham componentes de páginas já carregadas, e mesmo assim às vezes falham. Prefira `componentId` (pegue o id com `find_nodes` na página "00 · …").
- **Salvar renumera todos os ids e recarrega o documento.** Depois de `save_file`, consulte os ids de novo; um clone feito logo depois do salvamento pode se perder. O salvamento pode estourar o timeout de 20 s do MCP e ainda assim concluir: confira a data do arquivo antes de repetir.
- **Render que falha deixa nós pela metade** no destino (escondidos pelo recorte do pai). Se um `render` der erro, procure e apague os restos antes de salvar; senão o salvamento falha com "Missing instance geometry address".
- **Trocar um componente com `replace_id` órfã as instâncias dele.** Recrie também as instâncias que apontavam para o conjunto antigo.
- **Fonte ausente no Mac corrompe texto ao salvar.** O app grava o desenho dos glifos com a fonte substituta e, ao reabrir, os textos viram símbolos. Só use fontes instaladas (Bear Sans UI, IBM Plex Mono). Para consertar, reaplique a fonte em cada trecho pelo CLI (`penpot-import/fonts.js`).

## CLI headless

```bash
FIG=design/asylum/openpencil/Asylum.fig
op() { npx -y @open-pencil/cli "$@"; }

op tool list                                            # as 122 ferramentas
op tool describe render                                 # schema de uma ferramenta
op tool call get_components "$FIG" --args '{"name":"Button"}'
op tool call get_jsx "$FIG" --args '{"id":"0:123"}'
op tool call render "$FIG" -o copia.fig --args-file args.json
op export "$FIG" --node <id> -s 2 -o tela.png           # PNG para conferir
op export "$FIG" --page "00 · Botões" -o pagina.png
op eval "$FIG" -o copia.fig --stdin < script.js         # Plugin API, várias operações de uma vez
```

Armadilhas:

- **Cada chamada abre o arquivo do zero.** `switch_page` não persiste, e um `render` sem `parent_id` cai na **primeira página** (00 · Fundamentos). Para desenhar numa página, passe `parent_id` de um frame dela, ou faça tudo num `eval`, criando ou achando o frame na página certa.
- **Os ids mudam quando o `.fig` é gravado.** Depois de gravar, ache o nó pelo nome (`find_nodes` com `name`, ou `findOne` no `eval`). Por isso, dê nomes únicos aos boards.
- **Trabalhe numa cópia.** Grave com `-o` num arquivo do scratchpad, exporte e confira os PNGs, e só então copie de volta. Um `-w` errado no original não tem desfazer.
- **Ordem das páginas:** `figma.root.insertChild` reordena só na memória; o `.fig` grava as páginas na ordem em que foram criadas. Para pôr uma página nova no meio, recrie as páginas seguintes na ordem desejada, movendo os filhos.

## JSX do `render`

O mesmo formato que o `get_jsx` devolve. Antes de escrever, rode `get_jsx` numa peça parecida para copiar o estilo.

```jsx
<Frame name="Modal — Excluir conexão (vazio)" flex="col" w={520} p={20} gap={16}
       bg={designVar('color/bg/overlay')} rounded={14}
       stroke={designVar('color/border/strong')} shadow="0 24 64 #00000099">
  <Text size={14} weight={700} font="Bear Sans UI" color={designVar('color/text/default')}>Excluir a conexão?</Text>
  <Text w="fill" size={12.5} font="Bear Sans UI" color={designVar('color/text/muted')}>O banco continua intacto.</Text>
  <Frame flex="row" w="fill" gap={8} justify="end">
    <Instance of="Button" Type="Secondary" />
    <Instance of="Button" Type="Primary" />
  </Frame>
</Frame>
```

- **Layout:** `flex="row|col"`, `gap`, `p/px/py/pt…`, `justify`, `items`, `w`/`h` em px, `"hug"` ou `"fill"`, `grow`.
- **Tokens:** `designVar('color/…')`, `designVar('space/4')`, `designVar('radius/md')`. Funciona em cor (`bg`, `color`, `stroke`) e em número (`gap`, padding, `rounded`). O vínculo continua depois de gravar.
- **Variantes:** `<Instance of="Button" Type="Primary" />`. O `of` é o nome do conjunto e as props são as variantes (testado com Button, Chip e Toggle).
- **Ícones:** `<Instance of="asylum / git_branch" />`. Não use `<Icon>` (Iconify).
- **Texto de instância:** troque com `set_text` no nó de texto dela (ou `characters` no `eval`). Esse override sobrevive ao gravar.
- **Texto:** vai dentro de `<Text>`; repetição com JS dentro de `{}`.

## Plugin API no `eval`

É a API do Figma com diferenças. Tudo abaixo foi testado:

- **Variáveis:** não existe `figma.variables`. Use `figma.getLocalVariables()` e `figma.bindVariable(node.id, campo, variable.id)`. Os campos são `fills/0/color`, `strokes/0/color`, `cornerRadius`, `topLeftRadius`…, `itemSpacing` e `paddingTop`…. Para criar, use `figma.createVariable(nome, 'COLOR'|'FLOAT', collectionId, valor)`.
- **Componentes:** `figma.createComponentFromNode(frame)`. `figma.combineAsVariants(componentes, página)` empilha as variantes na origem; depois ponha auto-layout com wrap no conjunto (gap 24, padding 24, borda tracejada).
- **Auto-layout:** depois de `layoutMode`, defina `layoutSizingHorizontal/Vertical` e o tamanho, ou o frame encolhe. Sizing de filho (`FILL`, `HUG`) só pode ser aplicado depois que o pai tem `layoutMode`.
- **Retorno:** o código roda como corpo de função assíncrona; use `return` para devolver o resultado. As páginas são `figma.root.children` (tipo `CANVAS`).

## Fontes

- **No app:** Bear Sans UI (Regular, Medium, Bold) e IBM Plex Mono, as fontes do Zed do usuário. Em JSX: `font="Bear Sans UI" weight={500|700}` e `font="IBM Plex Mono"`.
- **No headless:** o registro de fontes vem vazio. Escreva os estilos com espaço (`'Semi Bold'`); `'SemiBold'` vira Regular sem erro. Defina a fonte, o tamanho e a altura de linha **no nó** e use `setRange…` só nos trechos diferentes, senão o texto volta com 2–3 linhas de altura.
- **Glifos que faltam:** a IBM Plex Mono não tem `↵`; escreva "⌘ Enter". `⌘ ⇧ ⌥ ⌫` funcionam.

## Armadilhas do JSX

- `ml`, `mt`, `mb`, `mr` não existem (são ignorados com aviso). Use um frame vazio de respiro ou padding no pai.
- Espaço no fim de um `<Text>` é cortado. Em código colorido por trechos, ponha o espaço no início do trecho seguinte (`[': ', ' ./api']` vira `[':', ' ./api']`).
- `properties` em `ComponentSet`: o `defaultValue` de BOOLEAN é texto (`'true'`/`'false'`).
- Na `Instance`, passe textos por `properties={{ label: '…' }}`: `label` como prop direta colide com uma prop do JSX e é ignorado.
- `position="absolute"` com `x`/`y` para popovers, menus e overlays dentro de um board com auto-layout.

## Ferramentas mais úteis

| Para | Ferramenta |
|---|---|
| achar componente | `get_components` (`name`, `source: "document"`) |
| ver estrutura da página | `get_page_tree` (`depth`, `root_id`) |
| ver uma peça como JSX | `get_jsx` |
| desenhar | `render` (`parent_id`, `x`, `y`, `replace_id`) |
| duplicar um board para começar dele | `clone_node`, ou `node.clone()` no `eval` |
| ajustar várias propriedades | `batch_update` |
| ligar token a nó existente | `bind_variable` |
| transformar frame em componente | `create_component`, `combine_as_variants` |
| criar página | `create_page` (veja a armadilha da ordem) |
| conferir | `export_image` (MCP) ou `op export` (CLI), `lint`, `describe` |
| salvar (MCP) | `save_file` |
