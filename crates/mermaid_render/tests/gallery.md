# Mermaid theme gallery

Open this file in Zed's Markdown preview. Switch between a light and a dark
editor theme and compare the node fills, label contrast, and connectors.
The renderer tests use these same diagrams.

## C4

### Context

```mermaid
C4Context
Person(user, "Reader")
System(api, "Catalog")
Rel(user, api, "Reads")
```

### Containers

```mermaid
C4Container
ContainerDb(db, "Catalog", "Postgres")
```

### Components

```mermaid
C4Component
Component_Ext(api, "Catalog", "HTTP")
```

### Dynamic

```mermaid
C4Dynamic
Person(user, "Reader")
System(api, "Catalog")
RelIndex(1, user, api, "Reads")
```

### Deployment

```mermaid
C4Deployment
Deployment_Node(host, "Server") {
  Container(api, "Catalog", "Rust")
}
```

## Agent flow

```mermaid
agentflow-beta TB
flow support["Support"]
  a["Ask"] --> b["Resolve"]
end
```

## Architecture

```mermaid
architecture-beta
service api(server)[API]
```

## Block

```mermaid
block-beta
    columns 2
    a["API"] b["Store"]
```

## Class

```mermaid
classDiagram
class Animal {
    +String name
}
Dog --|> Animal : inherits
```

## Cynefin

```mermaid
cynefin-beta
  clear
    "Runbook"
```

## Entity relationship

```mermaid
erDiagram
A { int id PK }
B { int id PK }
A ||--o{ B : has
```

## Event modeling

```mermaid
eventmodeling
tf 01 cmd AddItem
tf 02 evt ItemAdded
```

## Flowchart

```mermaid
flowchart TD
A[Hello] --> B[World]
B --> C{Decision}
C -->|Yes| D[OK]
C -->|No| E[Fail]
```

## Gantt

```mermaid
gantt
    title Test
    dateFormat YYYY-MM-DD
    section S
        Task :a1, 2025-01-01, 7d
```

## Git graph

```mermaid
gitGraph
    commit id: "init"
    branch dev
    commit id: "feat"
    checkout main
    merge dev
```

## Info

```mermaid
info
```

## Ishikawa

```mermaid
ishikawa-beta
  Delay
    Process
      Queue
```

## Journey

```mermaid
journey
    title Test
    section S
        Task: 5: Actor
```

## Kanban

```mermaid
kanban
  Todo
    Task
```

## Mindmap

```mermaid
mindmap
  root((Root))
    Child1
    Child2
```

## Packet

```mermaid
packet-beta
0-7: "Header"
```

## Pie

```mermaid
pie title Test
    "A" : 42
    "B" : 58
```

## Quadrant

```mermaid
quadrantChart
    title Test
    x-axis Low --> High
    y-axis Low --> High
    A: [0.3, 0.8]
    B: [0.7, 0.4]
```

## Radar

```mermaid
radar-beta
axis a["A"], b["B"], c["C"]
curve x["X"]{1, 2, 3}
```

## Railroad

```mermaid
railroad-beta
rule = terminal("a") ;
```

## Requirement

```mermaid
requirementDiagram
requirement api {
  id: 1
  text: Provide an API
}
```

## Sankey

```mermaid
sankey-beta
API,Store,5
API,Client,1
API2,Client,1
API2,Store,3
```

## Sequence

```mermaid
sequenceDiagram
Alice->>Bob: Hello
Bob-->>Alice: Hi
Note over Alice,Bob: A note
```

## State

```mermaid
stateDiagram-v2
[*] --> Idle
Idle --> Processing
Processing --> [*]
```

## Swimlane

```mermaid
swimlane-beta LR
A[Start] --> B[Done]
```

## Timeline

```mermaid
timeline
    title Test
    section 2020s
        2020 : Event A
        2022 : Event B
```

## Tree view

```mermaid
treeView-beta
  src/
    main.rs
```

## Treemap

```mermaid
treemap
  "Root"
    "API": 5
```

## Use case

```mermaid
usecase-beta
actor Client("Client")
Query("Query")
Client --> Query
```

## Venn

```mermaid
venn-beta
set A
set B
union A, B
```

## Wardley

```mermaid
wardley-beta
anchor User [0.9, 0.6]
component API [0.7, 0.5]
User -> API
```

## XY chart

```mermaid
xychart-beta
    title Test
    x-axis ["A", "B", "C"]
    y-axis "Val" 0 --> 10
    bar [3, 7, 5]
```

## ZenUML

```mermaid
zenuml
  Client->API: request
```
