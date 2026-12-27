// Run from the repository root after cargo build --release --locked.
import { strict as assert } from 'node:assert'
import { execFileSync, spawn } from 'node:child_process'
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { Agent, request } from 'node:http'
import { createServer } from 'node:net'
import os from 'node:os'
import { resolve } from 'node:path'
import { setTimeout as sleep } from 'node:timers/promises'

const smoke = process.argv[2] === '--smoke'
if (process.argv.length !== (smoke ? 3 : 2)) throw Error('usage: node scripts/bench.mjs [--smoke]')
const config = smoke ? { trials: 1, connections: 2, warmup: 4, requests: 20 }
                     : { trials: 5, connections: 16, warmup: 5000, requests: 100000 }
const binary = resolve(process.env.CARGO_TARGET_DIR || 'target',
  'release/json-server-rs' + (process.platform === 'win32' ? '.exe' : ''))
const posts = Array.from({length: 10000}, (_, i) =>
  ({id: i + 1, title: 't' + (i + 1), tag: 'abcd'[i % 4]}))
const fixture = JSON.stringify({posts})
const filtered = posts.filter(p => p.tag === 'a').slice(0, 10)
const filter = '/posts?tag=a&_limit=10'
const payload = JSON.stringify({title: 'added', tag: 'a'})
const cases = [
  ['lookup', '/posts/9000', posts[8999]],
  ['page', '/posts?_limit=10', posts.slice(0, 10)],
  ['filter', filter, filtered],
  ['unique-filter', filter + '&_r=', filtered],
  ['unique-search', '/posts?q=t99&_limit=10&_r=', posts.filter(p => p.title.includes('t99')).slice(0, 10)],
  ['insert', '/posts', null],
]
const host = '127.0.0.1'
const sha = data => createHash('sha256').update(data).digest('hex')
const command = (cmd, ...args) => execFileSync(cmd, args, {encoding: 'utf8'}).trim()
const report = {
  started: new Date(), revision: command('git', 'rev-parse', 'HEAD'),
  dirty: !!command('git', 'status', '--porcelain'), binarySha256: sha(readFileSync(binary)),
  fixtureSha256: sha(fixture), scriptSha256: sha(readFileSync(import.meta.filename)),
  rust: command('rustc', '-V'), node: process.version, platform: [os.platform(), os.release(), os.arch()],
  cpu: os.cpus()[0].model, logicalCpus: os.cpus().length, config, results: {}
}

function send(options, path, write) {
  return new Promise((accept, reject) => {
    const req = request({...options, path, method: write ? 'POST' : 'GET',
      headers: write ? {'content-type': 'application/json'} : {}}, res => {
      let body = ''
      res.setEncoding('utf8')
      res.on('data', chunk => body += chunk)
      res.on('error', reject)
      res.on('end', () => {
        if (res.statusCode !== (write ? 201 : 200)) reject(Error(path + ' HTTP ' + res.statusCode))
        else accept(body)
      })
    })
    req.on('error', reject)
    req.setTimeout(5000, () => req.destroy(Error('request timeout')))
    req.end(write ? payload : undefined)
  })
}

let active
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => { process.exitCode = 1; active?.kill() })
}

async function trial([name, path, expected]) {
  const socket = createServer().listen(0, host)
  await once(socket, 'listening')
  const {port} = socket.address()
  await new Promise(resolve => socket.close(resolve))
  const cwd = mkdtempSync(resolve(os.tmpdir(), 'json-rs-'))
  const agent = new Agent({keepAlive: true, maxSockets: config.connections})
  const options = {host, port, agent}
  const write = name === 'insert'
  try {
    writeFileSync(resolve(cwd, 'db.json'), fixture)
    active = spawn(binary, ['db.json', '--no-watch', '--host', host, '--port', String(port)],
      {cwd, stdio: ['ignore', 'ignore', 'inherit']})
    await once(active, 'spawn')
    for (let attempt = 0; ; attempt++) {
      assert.equal(active.exitCode, null, 'server exited')
      try {
        assert.deepEqual(JSON.parse(await send(options, '/posts/9000')), posts[8999])
        break
      } catch (e) {
        if (e.code !== 'ECONNREFUSED' || attempt >= 100) throw e
        await sleep(25)
      }
    }
    async function batch(count, offset) {
      const times = new Array(count)
      const bodies = new Array(count)
      let next = 0
      const start = performance.now()
      await Promise.all(Array.from({length: config.connections}, async () => {
        while (next < count) {
          const i = next++
          const url = path.endsWith('=') ? path + (offset + i) : path
          const before = performance.now()
          bodies[i] = await send(options, url, write)
          times[i] = performance.now() - before
        }
      }))
      const seconds = (performance.now() - start) / 1000
      // Check content outside the timed interval, including every generated ID.
      if (write) {
        const ids = new Set()
        for (const body of bodies) {
          const post = JSON.parse(body)
          assert.equal(post.title, 'added')
          ids.add(post.id)
        }
        for (let i = 1; i <= count; i++) assert(ids.has(posts.length + offset + i))
      } else {
        for (const body of new Set(bodies)) assert.deepEqual(JSON.parse(body), expected)
      }
      times.sort((a,b) => a-b)
      const percentile = p => times[Math.ceil(p * count) - 1]
      return {seconds, rps: count / seconds, p50ms: percentile(.5), p99ms: percentile(.99)}
    }
    await batch(config.warmup, 0)
    return await batch(config.requests, config.warmup)
  } finally {
    agent.destroy()
    if (active?.pid && active.exitCode === null && !active.signalCode) {
      const closed = once(active, 'close')
      active.kill()
      const timer = setTimeout(() => active.kill('SIGKILL'), 5000)
      await closed
      clearTimeout(timer)
    }
    active = undefined
    rmSync(cwd, {recursive: true, force: true})
  }
}

for (let i = 0; i < config.trials; i++) {
  for (const scenario of cases) {
    if (process.exitCode) throw Error('interrupted')
    const [name, path] = scenario
    const result = report.results[name] ??= {path, runs: []}
    result.runs.push(await trial(scenario))
    console.error(name, i + 1, Math.round(result.runs.at(-1).rps), 'req/s')
  }
}
for (const result of Object.values(report.results)) {
  result.median = {}
  for (const key of ['rps', 'p50ms', 'p99ms']) {
    const values = result.runs.map(run => run[key]).sort((a,b) => a-b)
    result.median[key] = values[Math.floor(values.length / 2)]
  }
}
console.log(JSON.stringify(report, null, 2))
