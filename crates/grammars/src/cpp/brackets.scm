("(" @open
  ")" @close)

("[" @open
  "]" @close)

("{" @open
  "}" @close)

("<" @open
  ">" @close)

(([
  "\""
  "L\""
  "u\""
  "U\""
  "u8\""
] @open
  "\"" @close)
  (#set! rainbow.exclude))

(("'" @open
  "'" @close)
  (#set! rainbow.exclude))
