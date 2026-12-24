import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { mkdtemp, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { invokeProg } from '../facade-process.js'
import { apply, testing } from '../index.js'

// PROG_FORMAT=compact, which prog's own Claude Code and Codex integrations
// export, removes `schema` from responses. The adapters read the full envelope,
// so they must ask for it whatever the environment says.
const binary = process.env.PROG_TEST_BINARY
const compact = { ...process.env, PROG_FORMAT: 'compact' }

function facadeHost(root) {
  return {
    sandboxPolicy: { resolve: () => ({ mode: 'danger-full-access', workspaceRoot: root }) },
    subprocess: {
      resolveExecutable: async command => command,
      spawn({ argv, cwd, signal, stdio }) {
        const child = spawn(argv[0], argv.slice(1), {
          cwd, env: compact, signal, stdio: [stdio.stdin, stdio.stdout, stdio.stderr],
        })
        const done = new Promise((resolve, reject) => {
          child.on('error', reject)
          child.on('close', (exitCode, exitSignal) => resolve({ exitCode, signal: exitSignal }))
        })
        return {
          stdin: child.stdin, stdout: child.stdout, stderr: child.stderr, done,
          terminate: () => child.kill(),
          waitForExit: () => done.then(() => true),
        }
      },
    },
  }
}

test('facade requests read the full envelope under a compact environment', { skip: !binary }, async () => {
  const root = await mkdtemp(join(tmpdir(), 'prog-dsh-format-'))
  const invoke = request => invokeProg(
    facadeHost(root), { signal: new AbortController().signal, deferContext() {} },
    { progCommand: binary, budgetBytes: 16384, graceMs: 1000 },
    { cwd: () => root, store: () => join(root, '.prog'), timeoutMs: 20000, ...request },
  )
  const observed = await invoke({ args: ['observe', '--stdin'], input: 'error: boom\n', schema: 'prog.disclosure' })
  for (const [schema, args] of [
    ['prog.inspect', ['inspect', '--goal=find failures', '--', observed.cursor]],
    ['prog.search', ['search', '--', observed.cursor, 'boom']],
    ['prog.disclosure', ['expand', '--', observed.cursor]],
    ['prog.evidence', ['evidence', '--path=/head/0', '--', observed.cursor]],
    ['prog.status', ['status']],
  ]) {
    assert.equal((await invoke({ args, schema })).schema, schema)
  }
})

test('result capture asks for the full envelope', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'prog-dsh-format-'))
  const script = join(dir, 'mock-prog.mjs')
  await writeFile(script, `
    for await (const _chunk of process.stdin);
    const at = process.argv.indexOf('--format')
    const full = at > 0 && process.argv[at + 1] === 'full' && at < process.argv.indexOf('observe')
    process.stdout.write(JSON.stringify({
      ...(full ? { schema: 'prog.disclosure' } : {}),
      cursor: 'pc1_abc', disclosure_verdict: { result: 'bounded_win' },
    }))
  `)
  let listener
  const warnings = []
  apply({
    logger: { warn: message => warnings.push(message) },
    on: (_name, candidate) => { listener = candidate },
  }, { minBytes: 8, progCommand: process.execPath, progArgs: [script] })
  const decision = await listener(
    { name: 'shell', signal: new AbortController().signal },
    { content: [{ type: 'text', text: 'long output '.repeat(200) }] },
    async () => ({ kind: 'accept' }),
  )
  assert.deepEqual(warnings, [])
  assert.equal(JSON.parse(decision.content[0].text).cursor, 'pc1_abc')
})

test('a compact prog result is recognized and never captured again', () => {
  const cursor = 'pc1_16f25bf33125444e8efec8ba506b99ac'
  assert.equal(testing.looksLikeProgResult(JSON.stringify({ cursor, status: 'complete', data: {} })), true)
  for (const other of [{ cursor: 'pc1_' }, { cursor: `${cursor} and more` }, { cursor: 7 }, { next: cursor }]) {
    assert.equal(testing.looksLikeProgResult(JSON.stringify(other)), false)
  }
})
