# Ícones do Asylum

## Origem

Estilo A · Macio, escolhido em dez/2026 para a casca "Plataforma" (Central × Código). A referência foi o openbot.run (linha arredondada, cantos generosos, poucas partes), ajustada ao Asylum: grade de 16 do set atual, traço da Bear Sans UI em 13–14 px e o raio dos cards (14–16) levado para os corpos dos ícones. Substitui a "gramática de motivos" do set anterior (losango nos nós de git, caret, acolchoado).

## Regras

- **Canvas:** viewBox 16×16, uma unidade = 1 px no tamanho de uso (16). Área viva de 1.75 a 14.25; pontas e setas podem passar até 14.75 por compensação óptica.
- **Construção:** só traço, `stroke-width` 1.5, `linecap` e `linejoin` round, sem preenchimento. Ícones sólidos (play_filled, stop, ellipsis) são só preenchimento, sem traço.
- **Um path por ícone:** o export (`script/export-asylum-icons`) e o GPUI esperam um único `<path>` com um `d` e um flag `filled`. Não há segundo tom, máscara nem `stroke-width` diferente dentro do mesmo ícone.
- **Corpos:** retângulo 12×11 (inbox) ou 12×8.75 (bot) com raio 3; balão 12×8.25 com raio 3 e cauda que desce até y 13.5 a partir de x 5; pasta com aba de raio 2 e corpo de raio 3; círculo grande de raio 6.1 (clock), círculo de busca de raio 4.75.
- **Cantos:** raio 3 em corpos com lado ≥ 10; raio 2 em partes menores (aba da pasta); raio 2.5 em sólidos de 9 (stop).
- **Nós:** círculos de raio 1.5 (git_branch, pull_request); nunca losango.
- **Pontos:** em ícone de traço, um ponto é um segmento curto (`H+0.5`) com ponta redonda, não um círculo (o círculo fica oco no render).
- **Vãos:** pelo menos 1.5 entre traços paralelos (borda do corpo até linha interna).
- **Detalhe:** no máximo 3–4 partes por ícone; chevrons sem barra no `code`.
- **Engrenagem:** 6 dentes, raio externo 6.2, interno 4.85, furo de raio 1.75.
- **Sol:** núcleo de raio 3, 8 raios de 5.15 a 6.4.

## Pipeline

```js
const n = (v) => +v.toFixed(3);
const rr = (x, y, w, h, r) => `M${n(x+r)} ${n(y)}H${n(x+w-r)}A${r} ${r} 0 0 1 ${n(x+w)} ${n(y+r)}V${n(y+h-r)}A${r} ${r} 0 0 1 ${n(x+w-r)} ${n(y+h)}H${n(x+r)}A${r} ${r} 0 0 1 ${n(x)} ${n(y+h-r)}V${n(y+r)}A${r} ${r} 0 0 1 ${n(x+r)} ${n(y)}Z`;
const circle = (cx, cy, r) => `M${n(cx-r)} ${n(cy)}a${r} ${r} 0 1 0 ${n(2*r)} 0a${r} ${r} 0 1 0 ${n(-2*r)} 0Z`;
const polar = (cx, cy, r, deg) => [cx + r * Math.cos(deg * Math.PI / 180), cy + r * Math.sin(deg * Math.PI / 180)];
function gear(cx, cy, count, ro, ri, top, base) {
  const pts = [];
  for (let i = 0; i < count; i++) {
    const a = (i / count) * Math.PI * 2 - Math.PI / 2;
    const p = (ang, r) => [cx + r * Math.cos(ang), cy + r * Math.sin(ang)];
    pts.push(p(a - base, ri), p(a - top, ro), p(a + top, ro), p(a + base, ri));
  }
  return 'M' + pts.map(([x, y]) => `${n(x)} ${n(y)}`).join('L') + 'Z';
}
// def: array de subpaths (traço) ou { filled: true, d: [...] }
function toSvg(def) {
  const { filled, d } = Array.isArray(def) ? { filled: false, d: def } : def;
  const path = d.join('');
  return filled
    ? `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="${path}" fill="currentColor" fill-rule="evenodd"/></svg>`
    : `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="${path}" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
}
```

No OpenPencil (`design/asylum/openpencil/Asylum.fig`, página "00 · Ícones"), cada `asylum / <nome>` tem `glyph > svg-path`. Para redesenhar, mude o desenho do `svg-path` que já existe: primeiro coloque o nó em x 0, y 0, 16×16 com `update_node`, depois aplique `set_path` com a rede vetorial em coordenadas de 16. Não troque o nó por outro (`replace_id`): as instâncias guardam alterações pelo id do vetor e o arquivo deixa de salvar. Também não redimensione depois do `set_path`, porque isso escala o desenho junto.

A página "00 · Ícones" mostra só o estilo A. Os ícones ainda não redesenhados ficam em "00 · Ícones (legado)" e não podem ser apagados, porque os boards usam esses componentes. Quando um ícone for redesenhado, mova a célula dele para a grade do estilo A com `reparent_node`. No código, a entrada dele em `script/asylum-icons.json` ganha `"motif": "macio"`; depois rode `script/export-asylum-icons` para gerar os SVGs em `assets/icons`. Ícone novo também precisa de uma variante em `IconName` (`crates/icons/src/icons.rs`).

## Tamanhos

Um só desenho, em 16 px: barra lateral, botões, linhas agrupadas (dentro do ladrilho de 26), status bar. Em 32 (ilustração de estado vazio) usa-se o mesmo desenho escalado. Vãos testados a 16.

## Partes compartilhadas

- Balão: `M5 2.5H11A3 3 0 0 1 14 5.5V7.75A3 3 0 0 1 11 10.75H7.75L5 13.5V10.75A3 3 0 0 1 2 7.75V5.5A3 3 0 0 1 5 2.5Z` (chat; thread soma as linhas `M5.25 5.5H10.75M5.25 7.75H8.75`).
- Nó de git: `circle(x, y, 1.5)`; tronco em x 4.5 de y 5 a 11, nós em y 3.5 e 12.5.
- Seta: haste + chevron com braços de 4.25 em 45° (arrow_up, user_arrow_up, arrow_right_left).

## Decisões

- Escolhido o A entre três candidatos (A macio, B macio com tom a 22%, C preciso de traço 1.25). O B ficou de fora porque o export só leva um path de um tom; o C lia como IDE.
- "Hoje" é um sol e "Precisa de você" uma bandeja, não sparkle e pessoa com check: o sparkle fica reservado para IA.
- "Agentes" é um robô (`bot`), não um grupo de pessoas, para separar agentes de colegas humanos.
- Os SVGs prontos ficam em `design/asylum/icons-v2/` (com `_manifest.json` no formato do `script/asylum-icons.json`) até a implementação; `assets/icons` ainda tem o set anterior.
- `sun`, `inbox` e `bot` não existem no `IconName`: precisam ser adicionados no código.

## Vizinhos

Renderize ícones novos ao lado de `clock`, `chat` e `folder`.
