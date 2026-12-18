export const meta = {
  name: 'asylum-ui-queue',
  description: 'Run asylum-ui-impl over a queue of approved Asylum boards, one after another',
  whenToUse: 'Several approved OpenPencil boards to implement in order. args: [{task, spec, files, crates}, ...]',
  phases: [{ title: 'Queue', detail: 'one asylum-ui-impl run per board, in order' }],
}

phase('Queue')
const results = []
for (const [index, item] of args.entries()) {
  log(`${index + 1}/${args.length}: ${item.task.slice(0, 80)}`)
  try {
    const result = await workflow({ scriptPath: '/Users/viniengelage/Projects/fork-zed/.claude/workflows/asylum-ui-impl.js' }, item)
    results.push({ task: item.task, implementation: result.implementation, findings: result.findings.length, fix: result.fixSummary })
  } catch (error) {
    results.push({ task: item.task, error: String(error) })
  }
}
return results
