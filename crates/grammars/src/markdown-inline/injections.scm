((html_tag) @injection.content
  (#set! injection.language "html")
  (#set! injection.combined)
  (#set! injection.exclude_from_outline))

((latex_block) @injection.content
  (#set! injection.language "latex"))
