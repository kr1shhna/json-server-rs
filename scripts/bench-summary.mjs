import { existsSync, readFileSync } from 'node:fs'
import { join } from 'node:path'

const read = name => JSON.parse(readFileSync(join(process.argv[2], name), 'utf8'))
const current = read('current.json')
const base = existsSync(join(process.argv[2], 'base.json')) ? read('base.json') : null

console.log('## HTTP benchmarks')
console.log(`Medians across ${current.config.trials} trials at ${current.config.connections} connections.`)
console.log()
console.log('| Workload | req/s | Base req/s | Change | p50 ms | p99 ms |')
console.log('|---|---:|---:|---:|---:|---:|')
for (const [name, result] of Object.entries(current.results)) {
  const {rps, p50ms, p99ms} = result.median
  const previous = base?.results[name].median.rps
  const change = previous ? ((rps / previous - 1) * 100).toFixed(1) + '%' : '—'
  console.log(`| ${name} | ${Math.round(rps)} | ${previous ? Math.round(previous) : '—'} | ${change} | ${p50ms.toFixed(3)} | ${p99ms.toFixed(3)} |`)
}
