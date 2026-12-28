import assert from 'node:assert/strict'
import { spawn, spawnSync } from 'node:child_process'
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, readFileSync, readdirSync, existsSync, linkSync, chmodSync, statSync, symlinkSync, renameSync, copyFileSync } from 'node:fs'
import { setTimeout as delay } from 'node:timers/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { createInterface } from 'node:readline'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'

const bridge = fileURLToPath(new URL('lyon-acp.mjs', import.meta.url))

function cleanupBridge(t, child, root) {
  const closed = new Promise(resolve => child.once('close', resolve))
  t.after(async () => {
    child.stdin.end()
    const timer = setTimeout(() => child.kill(), 3000)
    const code = await closed
    clearTimeout(timer)
    rmSync(root, { recursive: true, force: true, maxRetries: 5 })
    assert.equal(code, 0)
  })
}

test('invalid prompts, overrides and foreign state cannot start a turn', { timeout: 10000 }, async t => {
  const root = mkdtempSync(join(tmpdir(), 'lyon-acp-'))
  const cwd = join(root, 'work')
  mkdirSync(cwd)
  const child = spawn(process.execPath, [bridge, process.execPath, 'agent', '--always-approve', 'stdio'], {
    cwd, env: { ...process.env, XDG_STATE_HOME: root }
  })
  cleanupBridge(t, child, root)
  const replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  let id = 0
  async function rpc(method, params) {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params }) + '\n')
    const msg = JSON.parse((await replies.next()).value)
    assert.equal(msg.id, id)
    return msg
  }
  assert.match((await rpc('session/new', { cwd })).error.message, /Initialize/)
  await rpc('initialize', { protocolVersion: 1 })
  assert.match((await rpc('session/new', { cwd: root })).error.message, /Workspace/)
  assert.match((await rpc('session/new', { cwd, mcpServers: [{}] })).error.message, /MCP/)
  assert.match((await rpc('session/resume', { cwd, sessionId: '../outside' })).error.message, /Invalid session/)
  const { sessionId } = (await rpc('session/new', { cwd, _meta: { rules: 'instructions' } })).result
  for (const block of [{ type: 'image' }, { type: 'text', text: ' ' }, { type: 'text', text: '界'.repeat(1400000) }]) {
    const reply = await rpc('session/prompt', { sessionId, prompt: [block] })
    assert.match(reply.error.message, /text/)
  }
  assert.equal((await rpc('session/set_model', { sessionId, modelId: 'foreign' })).error.code, -32602)
  assert.equal((await rpc('session/set_model', { sessionId: 'missing', modelId: 'lyon-default' })).error.code, -32602)
  assert.deepEqual((await rpc('session/set_model', { sessionId, modelId: 'lyon-default' })).result, {})
  assert.equal((await rpc('session/prompt', { sessionId: 'missing', prompt: [] })).error.code, -32602)
  assert.equal((await rpc('session/cancel', null)).error.code, -32602)
  assert.equal((await rpc('session/other', { sessionId })).error.code, -32601)
  const target = join(root, 'saved')
  writeFileSync(target, '{}', { mode: 0o600 })
  linkSync(target, join(root, 'lyon-orca', sessionId + '.json'))
  assert.match((await rpc('session/resume', { cwd, sessionId })).error.message, /Unsafe session state/)
})

test('cancel stops the process group and malformed streams close pending tools', {
  skip: process.platform === 'win32', timeout: 10000
}, async t => {
  const root = mkdtempSync(join(tmpdir(), 'lyon-tree-'))
  const cwd = join(root, 'work')
  mkdirSync(cwd)
  const cli = join(root, 'cli')
  writeFileSync(cli, `#!/bin/sh
input=$(cat)
echo '{"type":"tool_start","call_id":"t","name":"read_file"}'
if [ "$input" = bad ]; then echo 'invalid'; exit 1; fi
(sleep 0.6; touch escaped) &
echo '{"type":"delta","text":"running"}'
wait
`, { mode: 0o700 })
  const child = spawn(process.execPath, [bridge, cli], { cwd, env: { ...process.env, XDG_STATE_HOME: root } })
  cleanupBridge(t, child, root)
  const replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const next = async () => JSON.parse((await replies.next()).value)
  const send = (id, method, params) => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  send(1, 'initialize', { protocolVersion: 1 })
  await next()
  send(2, 'session/new', { cwd })
  const { sessionId } = (await next()).result
  for (const text of ['bad', 'notify', 'request']) {
    send(3, 'session/prompt', { sessionId, prompt: [{ type: 'text', text }] })
    assert.equal((await next()).params.update.status, 'in_progress')
    if (text !== 'bad') {
      assert.equal((await next()).params.update.content.text, 'running')
      send(text === 'request' ? 0 : undefined, 'session/cancel', { sessionId })
      if (text === 'request') assert.deepEqual(await next(), { jsonrpc: '2.0', id: 0, result: {} })
    }
    assert.equal((await next()).params.update.status, 'failed')
    const reply = await next()
    assert.equal(reply.id, 3)
    if (text !== 'bad') assert.equal(reply.result.stopReason, 'cancelled')
    else assert.equal(reply.error.message, 'Invalid CLI stream')
  }
  send(undefined, 'session/cancel', { sessionId: 'missing' })
  send(undefined, 'session/other', {})
  send(4, 'x.ai/models/list', {})
  assert.equal((await next()).id, 4)
  await delay(800)
  assert.equal(existsSync(join(cwd, 'escaped')), false)
})

const unix = { skip: process.platform === 'win32', timeout: 15000 }

function fixture(t, script) {
  const root = mkdtempSync(join(tmpdir(), 'orca-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const cli = join(root, 'cli')
  writeFileSync(cli, '#!/bin/sh\n' + script, { mode: 0o700 })
  const cwd = join(root, 'work')
  mkdirSync(cwd)
  async function start(args = [], dir = cwd, binary = cli, preload, initialize = true) {
    const child = spawn(process.execPath, [...(preload ? ['--import', preload] : []), bridge, binary, ...args], {
      cwd: dir, env: { ...process.env, XDG_STATE_HOME: root }
    })
    let stderr = ''
    child.stderr.on('data', buf => { stderr += buf })
    const closed = new Promise(resolve => child.once('close', resolve))
    t.after(async () => {
      child.stdin.end()
      const timer = setTimeout(() => child.kill(), 2000)
      const code = await closed
      clearTimeout(timer)
      assert.equal(code, 0, stderr)
    })
    const replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
    const next = async () => JSON.parse((await replies.next()).value)
    let id = 0
    function send(method, params) {
      child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: ++id, method, params }) + '\n')
    }
    async function rpc(method, params) {
      send(method, params)
      const updates = []
      for (;;) {
        const msg = await next()
        if (msg.method === 'session/update') updates.push(msg.params.update)
        else {
          assert.equal(msg.id, id)
          return { ...msg, updates }
        }
      }
    }
    if (initialize) assert.equal((await rpc('initialize', { protocolVersion: 1 })).result.protocolVersion, 1)
    const prompt = (sessionId, text) => rpc('session/prompt', { sessionId, prompt: [{ type: 'text', text }] })
    const open = async () => (await rpc('session/new', { cwd: dir })).result.sessionId
    const resume = sessionId => rpc('session/resume', { cwd: dir, sessionId })
    return { child, closed, next, send, rpc, prompt, open, resume }
  }
  return { root, cwd, cli, start }
}

test('stdin rejects a request over 8 MiB before newline or EOF', { timeout: 10000 }, async t => {
  const child = spawn(process.execPath, [bridge, process.execPath])
  t.after(() => child.kill())
  const closed = new Promise(resolve => child.once('close', resolve))
  const replies = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const limit = 8 * 1024 * 1024
  const init = '{"id":1,"method":"initialize","params":{"protocolVersion":1}}'
  child.stdin.write(init.padEnd(limit) + '\n')
  assert.equal(JSON.parse((await replies.next()).value).result.protocolVersion, 1)
  child.stdin.write(Buffer.alloc(limit + 1, 32))
  assert.deepEqual(JSON.parse((await replies.next()).value), {
    jsonrpc: '2.0', id: null, error: { code: -32600, message: 'Request line exceeds 8 MiB' }
  })
  assert.equal(await closed, 1)
})

test('Rust null subagent IDs and Go tool results preserve pairing and failure details', unix, async t => {
  const { start } = fixture(t, `
case "$(cat)" in
rust) cat <<'EOF'
{"type":"thinking","text":"private"}
{"type":"tool_start","call_id":null,"name":"subagent"}
{"type":"tool_start","call_id":null,"name":"subagent"}
{"type":"tool_start","call_id":null,"name":"read"}
{"type":"tool_end","call_id":null,"name":"read","ok":true}
{"type":"tool_end","call_id":null,"name":"subagent","ok":false,"status":"blocked","summary":"permission denied Bearer secret123 ${'界'.repeat(300)}","output":"fallback"}
{"type":"tool_end","call_id":null,"name":"subagent","ok":true}
EOF
;;
go) cat <<'EOF'
{"type":"session.started","session":"saved"}
{"type":"tool_call","call_id":"g","name":"read"}
{"type":"tool_result","call_id":"g","status":"unknown","error":{"message":"timeout token=hidden"}}
EOF
;;
duplicate) echo '{"type":"tool_start","call_id":"a"}'; echo '{"type":"tool_call","call_id":"a"}';;
empty) echo '{"type":"tool_start","call_id":""}'; echo '{"type":"tool_end","call_id":"","ok":true}';;
unpaired) echo '{"type":"tool_result","name":"read"}';;
esac
echo '{"type":"result","session":"saved","ok":true,"text":"done"}'`)
  const client = await start()
  const id = await client.open()
  for (const name of ['rust', 'go']) {
    const { result, error, updates } = await client.prompt(id, name)
    assert.ifError(error)
    assert.equal(result.stopReason, 'end_turn')
    const calls = updates.filter(u => u.sessionUpdate === 'tool_call').map(u => u.toolCallId)
    const ends = updates.filter(u => u.sessionUpdate === 'tool_call_update')
    assert.equal(new Set(calls).size, name === 'rust' ? 3 : 1)
    assert.ok(calls.every(Boolean))
    assert.deepEqual(ends.map(u => u.toolCallId), name === 'rust' ? [calls[2], calls[0], calls[1]] : ['g'])
    assert.deepEqual(ends.map(u => u.status), name === 'rust' ? ['completed', 'failed', 'completed'] : ['failed'])
    const failed = ends.find(u => u.status === 'failed')
    assert.equal(failed._meta.status, name === 'rust' ? 'blocked' : 'unknown')
    const [block] = failed.content
    assert.equal(block.type, 'content')
    assert.equal(block.content.type, 'text')
    assert.match(block.content.text, name === 'rust' ? /permission denied/ : /timeout/)
    assert.doesNotMatch(block.content.text, /secret123|hidden|�/)
    assert.ok(Buffer.byteLength(block.content.text) <= 512)
    if (name === 'rust') assert.match(block.content.text, /界$/)
  }
  assert.match((await client.prompt(id, 'duplicate')).error.message, /duplicate/i)
  const empty = await client.prompt(id, 'empty')
  assert.match(empty.error.message, /invalid tool ID/i)
  assert.deepEqual(empty.updates, [])
  assert.match((await client.prompt(id, 'unpaired')).error.message, /unpaired/i)
})


test('resume across turns checks workspace, backend and private state', unix, async t => {
  const { start, root, cli } = fixture(t, `
if [ "$(cat)" = first ]; then [ "$#" = 3 ] || exit 1
else [ "$3:$4" = --resume:saved ] || exit 2; fi
echo '{"type":"result","session":"saved","ok":true}'`)
  const first = await start()
  const id = await first.open()
  assert.equal((await first.prompt(id, 'first')).result.stopReason, 'end_turn')
  const dir = join(root, 'lyon-orca')
  const file = join(dir, id + '.json')
  assert.equal(statSync(dir).mode & 0o777, 0o700)
  assert.equal(statSync(file).mode & 0o777, 0o600)
  first.child.stdin.end()
  await first.closed
  const client = await start()
  assert.ok((await client.resume(id)).result)
  for (const text of ['second', 'third']) assert.equal((await client.prompt(id, text)).result.stopReason, 'end_turn')
  const other = join(root, 'other')
  mkdirSync(other)
  const binary = join(root, 'other-cli')
  copyFileSync(cli, binary)
  for (const foreign of [await start([], other), await start([], undefined, binary)]) {
    assert.match((await foreign.resume(id)).error.message, /workspace and backend/)
  }
  chmodSync(dir, 0o755)
  assert.match((await client.resume(id)).error.message, /Unsafe session directory/)
  assert.equal(statSync(dir).mode & 0o777, 0o755)
  chmodSync(dir, 0o700)
  for (const mode of [0o644, 0o400]) {
    chmodSync(file, mode)
    assert.match((await client.resume(id)).error.message, /Unsafe session state/)
  }
  chmodSync(file, 0o600)
  renameSync(file, file + '.real')
  symlinkSync(file + '.real', file)
  assert.match((await client.resume(id)).error.message, /Unsafe session state/)
})

test('legacy argv pairs concurrent calls and limits UTF-8 prompts without NUL', unix, async t => {
  const { start } = fixture(t, `
[ "$3" = "--prompt=${'界'.repeat(4000)}" ] || exit 1
cat <<'EOF'
{"type":"tool_call","name":"read"}
{"type":"tool_call","name":"read"}
{"type":"tool_result","name":"read","ok":true}
{"type":"tool_result","name":"read","ok":true}
{"type":"result","session":"old","text":"ok"}
EOF`)
  const client = await start(['--legacy-argv', 'agent', 'stdio'])
  const id = await client.open()
  const { result, updates } = await client.prompt(id, '界'.repeat(4000))
  assert.equal(result.stopReason, 'end_turn')
  const [a, b, c, d] = updates.map(u => u.toolCallId)
  assert.notEqual(a, b)
  assert.deepEqual([c, d], [a, b])
  for (const text of ['界'.repeat(4000) + 'a', 'a\0b']) assert.match((await client.prompt(id, text)).error.message, /12000 bytes without NUL/)
})

test('error followed by a successful result still fails the turn', unix, async t => {
  const { start } = fixture(t, `
cat >/dev/null
echo '{"type":"error","message":"profile rejected"}'
echo '{"type":"result","ok":true,"session":"s"}'`)
  const client = await start()
  const { error } = await client.prompt(await client.open(), 'run')
  assert.match(error.message, /profile rejected/)
})

test('tasks_updated forwards normalized ACP plans and clears missing or invalid task lists', unix, async t => {
  const { start } = fixture(t, `
case "$(cat)" in
mixed) echo '{"type":"tasks_updated","tasks":[{"text":"Ship it","priority":"high","status":"in_progress"},{"text":"","content":"Fallback","priority":"low","status":"completed"},{"text":"Cancelled","priority":"urgent","status":"cancelled"},{"text":"Stale","status":"unknown"},{"priority":"high"},{"text":7,"status":"completed"}]}';;
null-entry) echo '{"type":"tasks_updated","tasks":[null]}';;
primitives) echo '{"type":"tasks_updated","tasks":[false,7,"x"]}';;
object) echo '{"type":"tasks_updated","tasks":{"text":"x"}}';;
missing) echo '{"type":"tasks_updated"}';;
esac
echo '{"type":"result","session":"saved","ok":true}'`)
  const client = await start()
  const id = await client.open()
  const { result, updates } = await client.prompt(id, 'mixed')
  assert.equal(result.stopReason, 'end_turn')
  assert.deepEqual(updates, [{
    sessionUpdate: 'plan',
    entries: [
      { content: 'Ship it', priority: 'high', status: 'in_progress' },
      { content: 'Fallback', priority: 'low', status: 'completed' },
      { content: 'Cancelled', priority: 'medium', status: 'completed' },
      { content: 'Stale', priority: 'medium', status: 'pending' },
      { content: '', priority: 'high', status: 'pending' },
      { content: '7', priority: 'medium', status: 'completed' }
    ]
  }])
  for (const text of ['null-entry', 'primitives', 'object', 'missing']) {
    assert.deepEqual((await client.prompt(id, text)).updates, [{ sessionUpdate: 'plan', entries: [] }])
  }
})

test('run_end failure, bounded redacted diagnostics and oversized CLI lines', unix, async t => {
  const { start } = fixture(t, `
case "$(cat)" in
end) echo '{"type":"result","ok":true,"session":"s"}'
     echo '{"type":"run_end","ok":false,"message":"denied api_key=secret123"}';;
error) echo '{"type":"error","message":"old"}'
       echo '{"type":"error","error":{"message":"bad profile password=secret123"}}'; exit 1;;
stderr) echo 'startup failed Authorization: Bearer secret123' >&2
        head -c 65536 /dev/zero | tr '\\000' x >&2; echo tail_marker >&2; exit 2;;
limit) head -c 8388608 /dev/zero | tr '\\000' ' '; echo
       echo '{"type":"result","session":"s","ok":true}';;
huge) head -c 8388609 /dev/zero | tr '\\000' ' '; sleep 30;;
esac`)
  const client = await start()
  const id = await client.open()
  assert.equal((await client.prompt(id, 'limit')).result.stopReason, 'end_turn')
  for (const [text, reason] of [['end', /denied/], ['error', /bad profile/], ['stderr', /startup failed/], ['huge', /8 MiB/]]) {
    const { error } = await client.prompt(id, text)
    assert.match(error.message, reason)
    assert.doesNotMatch(error.message, /secret123|tail_marker/)
    assert.ok(Buffer.byteLength(error.message) < 4200)
  }
})

test('reject unknown and unsafe startup arguments even around launch markers', () => {
  for (const flag of ['--yolo', '--dangerously-skip-permissions', '--sandbox=off', '--allow-shell', '--unknown', 'foreign']) {
    for (const args of [[flag, 'agent', 'stdio'], ['agent', flag, 'stdio'], [flag, '--version']]) {
      const run = spawnSync(process.execPath, [bridge, process.execPath, ...args], { encoding: 'utf8', timeout: 3000 })
      assert.equal(run.status, 1, args.join(' '))
      assert.match(run.stderr, /argument|option/i)
    }
  }
})

test('SIGTERM and broken stdout stop the child group without crashing', unix, async t => {
  const { start, cwd } = fixture(t, `
input=$(cat)
(sleep 0.6; touch "$input") &
echo '{"type":"delta","text":"running"}'
wait`)
  for (const text of ['term', 'pipe']) {
    const client = await start()
    const sessionId = await client.open()
    client.send('session/prompt', { sessionId, prompt: [{ type: 'text', text }] })
    assert.equal((await client.next()).params.update.content.text, 'running')
    if (text === 'term') client.child.kill('SIGTERM')
    else {
      client.child.stdout.destroy()
      client.send('x.ai/models/list', {})
    }
    assert.equal(await client.closed, 0)
  }
  await delay(800)
  for (const file of ['term', 'pipe']) assert.equal(existsSync(join(cwd, file)), false)
})

test('a backend that leaves processes behind gets them stopped, in its group or not', unix, async t => {
  // Each backend writes its result, records the PID of a sleeper it leaves behind, and
  // exits: the sleeper holds the pipes, ignores SIGTERM, or sits in a session of its own.
  const own = spawnSync('setsid', ['true']).status === 0
  const { start, cwd } = fixture(t, `
input=$(cat)
case "$input" in
  ignore) trap '' TERM; sleep 30 & echo $! > "$input";;
  other) setsid sleep 30 & echo $! > "$input";;
  *) sleep 30 & echo $! > "$input";;
esac
echo '{"type":"result","session":"saved","ok":true}'`)
  for (const mode of ['plain', 'ignore', ...(own ? ['other'] : [])]) {
    const client = await start()
    const id = await client.open()
    const { result, error } = await client.prompt(id, mode)
    assert.ifError(error)
    assert.equal(result.stopReason, 'end_turn', `${mode}: the pipes a sleeper holds must not hold the turn`)
    const pid = Number(readFileSync(join(cwd, mode), 'utf8'))
    for (let i = 0; i < 40 && alive(pid); i++) await delay(50)
    assert.equal(alive(pid), false, `${mode}: the sleeper outlived the backend`)
  }
})

test('SIGTERM asks the backend first and makes sure of what ignores it', unix, async t => {
  // Stopping the bridge asks the backend with SIGTERM, so its own handlers run, and
  // then makes sure of a backend that ignores it: KILL once the grace runs out.
  const { start, cwd } = fixture(t, `
input=$(cat)
if [ "$input" = ignore ]; then trap '' TERM; else trap 'touch asked' TERM; fi
sleep 30 &
echo '{"type":"delta","text":"running"}'
wait`)
  for (const text of ['ask', 'ignore']) {
    rmSync(join(cwd, 'asked'), { force: true })
    const client = await start()
    const sessionId = await client.open()
    client.send('session/prompt', { sessionId, prompt: [{ type: 'text', text }] })
    assert.equal((await client.next()).params.update.content.text, 'running')
    const started = Date.now()
    client.child.kill('SIGTERM')
    assert.equal(await client.closed, 0)
    assert.ok(Date.now() - started < 5000, `${text}: the bridge lingered after SIGTERM`)
    assert.equal(existsSync(join(cwd, 'asked')), text === 'ask', `${text}: the backend saw a TERM only when it handles one`)
  }
})

function alive(pid) {
  try { process.kill(pid, 0) }
  catch (err) { return err.code === 'EPERM' }
  try { return readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1][0] !== 'Z' }
  catch { return true }
}

test('a backend that exited unreaped is nothing left to stop', {
  // macOS answers kill(-pgid) with EPERM while the group holds only exited, unreaped
  // members: XNU's killpg1 walks past zombies and reports the empty walk as EPERM, and
  // that is the state a backend is in while its last lines are read. Linux signals such
  // a group without error, so its rule is emulated from /proc here; macOS runs the real
  // one in the cancel and malformed-stream tests above.
  skip: process.platform !== 'linux' || !existsSync('/proc/self/stat'), timeout: 10000
}, async t => {
  const { root, start } = fixture(t, `
input=$(cat)
echo '{"type":"tool_start","call_id":"t","name":"read_file"}'
echo 'invalid'
exit 1`)
  const shim = join(root, 'xnu-kill.mjs')
  writeFileSync(shim, `import { readdirSync, readFileSync } from 'node:fs'
const kill = process.kill
process.kill = (pid, sig) => {
  if (pid < 0) {
    const members = readdirSync('/proc').filter(name => /^\\d+$/.test(name)).map(name => {
      try { const stat = readFileSync('/proc/' + name + '/stat', 'utf8'); return stat.slice(stat.lastIndexOf(') ') + 2).split(' ') }
      catch { return null }
    }).filter(stat => stat && Number(stat[2]) === -pid)
    if (members.length && members.every(stat => stat[0] === 'Z')) throw Object.assign(new Error('kill EPERM'), { code: 'EPERM' })
  }
  return kill(pid, sig)
}`)
  const client = await start([], undefined, undefined, shim)
  const { error, updates } = await client.prompt(await client.open(), 'bad')
  assert.match(error.message, /Invalid CLI stream/)
  assert.deepEqual(updates.map(u => u.status), ['in_progress', 'failed'])
})

test('R4-RM-07 a cancel sent as a request is answered once; as a notification it stays silent', unix, async t => {
  const { start } = fixture(t, `
if [ "$(cat)" = run ]; then echo '{"type":"delta","text":"running"}'; sleep 30; fi
echo '{"type":"result","session":"saved","ok":true,"text":"done"}'`)
  const client = await start()
  const sessionId = await client.open()
  // Nothing runs: the request is still answered, once, and nothing follows it.
  const idle = await Promise.race([client.rpc('session/cancel', { sessionId }), delay(3000).then(() => null)])
  assert.ok(idle, 'a cancel request must be answered, not left to the client\'s own timeout')
  assert.deepEqual(idle.result, {})
  assert.equal(idle.error, undefined)
  assert.deepEqual(idle.updates, [])
  client.send('session/prompt', { sessionId, prompt: [{ type: 'text', text: 'run' }] })
  assert.equal((await client.next()).params.update.content.text, 'running')
  // A running turn: one answer for the cancel's own ID, then the turn's own reply.
  const running = await Promise.race([client.rpc('session/cancel', { sessionId }), delay(3000).then(() => null)])
  assert.ok(running, 'the cancel of a running turn must be answered')
  assert.deepEqual(running.result, {})
  assert.equal(running.error, undefined)
  assert.deepEqual(running.updates, [])
  const reply = await Promise.race([client.next(), delay(3000).then(() => null)])
  assert.equal(reply?.result?.stopReason, 'cancelled')
  assert.equal(reply.error, undefined)
  // The ACP notification gets no answer at all, with or without a null ID: the next
  // message is the reply to the next request, and the idle session still runs a turn.
  client.child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'session/cancel', params: { sessionId } }) + '\n')
  client.child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id: null, method: 'session/cancel', params: { sessionId } }) + '\n')
  assert.equal((await client.rpc('x.ai/models/list', {})).result.currentModelId, 'lyon-default')
  assert.deepEqual((await client.rpc('x.ai/models/list', {})).updates, [])
  assert.equal((await client.prompt(sessionId, 'again')).result.stopReason, 'end_turn')
})

test('R4-RM-08 a known method reports a bad session or model as invalid params; only an unknown method is not found', unix, async t => {
  const { start } = fixture(t, `echo '{"type":"result","session":"saved","ok":true,"text":"done"}'`)
  const client = await start()
  const sessionId = await client.open()
  // The method exists: its session and model parameters are what failed.
  for (const params of [
    { sessionId, modelId: 'unavailable-model' },
    { sessionId: 'missing-session', modelId: 'lyon-default' },
    { sessionId: 'missing-session', modelId: 'unavailable-model' },
    { modelId: 'lyon-default' },
  ]) {
    const reply = await client.rpc('session/set_model', params)
    assert.equal(reply.error?.code, -32602, JSON.stringify(params))
    assert.equal(reply.result, undefined)
  }
  assert.deepEqual((await client.rpc('session/set_model', { sessionId, modelId: 'lyon-default' })).result, {})
  // A prompt for a session that does not exist is refused the same way, without a turn.
  for (const params of [{ sessionId: 'missing-session', prompt: [{ type: 'text', text: 'hi' }] }, { prompt: [{ type: 'text', text: 'hi' }] }]) {
    const reply = await client.rpc('session/prompt', params)
    assert.equal(reply.error?.code, -32602, JSON.stringify(params))
    assert.deepEqual(reply.updates, [])
  }
  assert.equal((await client.prompt(sessionId, 'hi')).result.stopReason, 'end_turn')
  // A method the bridge does not implement is the only "not found"; before
  // initialization every other request still fails as it always did.
  for (const method of ['session/set_mode', 'session/load', 'fs/read_text_file', 'not/a/method']) {
    const reply = await client.rpc(method, { sessionId })
    assert.equal(reply.error?.code, -32601, method)
    assert.match(reply.error.message, /method/i)
  }
  const fresh = await start([], undefined, undefined, undefined, false)
  for (const method of ['session/cancel', 'session/set_model', 'session/prompt']) {
    assert.equal((await fresh.rpc(method, { sessionId: 'any', modelId: 'lyon-default' })).error.message, 'Initialize first')
  }
})

test('R4-RM-08 followup: malformed session/new and session/resume params are invalid, not internal', unix, async t => {
  const { start, cwd, root } = fixture(t, `echo '{"type":"result","session":"saved","ok":true,"text":"done"}'`)
  const { child, next } = await start()
  // Every request is one write and one read through the fixture's own reader (`next`
  // already returns the parsed message), so no second reader can consume a line.
  let seq = 0
  function write(id, method, params) {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  }
  async function call(method, params) {
    const id = ++seq
    write(id, method, params)
    for (;;) {
      const msg = await next()
      if (msg.method === 'session/update') continue
      assert.equal(msg.id, id)
      return msg
    }
  }
  // Every malformed shape of a known method answers -32602 Invalid params; an
  // answer that is not -32602 means the bridge mistook the caller's input for an
  // internal failure.
  const wrong = []
  for (const [method, params] of [
    ['session/new', null],
    ['session/new', {}],
    ['session/new', { cwd: 42 }],
    ['session/new', { cwd: 'not/an/absolute/path' }],
    ['session/new', { cwd: '/nonexistent/lyon/workspace' }],
    ['session/new', { cwd, mcpServers: 'external' }],
    ['session/new', { cwd, additionalDirectories: 'elsewhere' }],
    ['session/resume', null],
    ['session/resume', {}],
    ['session/resume', { cwd: 42 }],
    ['session/resume', { cwd: 'not/an/absolute/path' }],
    ['session/resume', { cwd: '/nonexistent/lyon/workspace' }],
    ['session/resume', { cwd }],
    ['session/resume', { cwd, sessionId: 'not-a-uuid' }],
    ['session/resume', { cwd, sessionId: 7 }],
    ['session/resume', { cwd, sessionId: '../outside' }],
    ['session/resume', { cwd, sessionId: '00000000-0000-0000-0000-000000000000' }],
    // initialize: its params are the caller's shape too.
    ['initialize', null],
    ['initialize', 'string'],
    ['initialize', {}],
    // Optional fields have a type and typed elements; a wrong one is not "absent".
    ['session/new', { cwd, mcpServers: {} }],
    ['session/new', { cwd, mcpServers: null }],
    ['session/new', { cwd, mcpServers: [null] }],
    ['session/new', { cwd, mcpServers: ['named'] }],
    ['session/new', { cwd, additionalDirectories: 42 }],
    ['session/new', { cwd, additionalDirectories: [null] }],
    ['session/new', { cwd, additionalDirectories: ['/tmp', 7] }],
  ]) {
    const reply = await call(method, params)
    if (reply.error?.code !== -32602 || reply.result !== undefined) {
      wrong.push(`${method} ${JSON.stringify(params)} => ${reply.error ? reply.error.code : 'result'} ${JSON.stringify(reply.error?.message ?? reply.result)}`)
    }
  }
  assert.deepEqual(wrong, [])
  // None of that was accepted, so none of it started a session or wrote state: the
  // state directory exists only because a resume looked for its file.
  const stateDir = join(root, 'lyon-orca')
  assert.deepEqual(existsSync(stateDir) ? readdirSync(stateDir) : [], [])
  // A fresh bridge answers a malformed initialize the same way and stays
  // uninitialized: other methods still get the protocol-state "Initialize first".
  const fresh = await start([], undefined, undefined, undefined, false)
  for (const params of [null, 'string', {}]) {
    const reply = await fresh.rpc('initialize', params)
    assert.equal(reply.error?.code, -32602, JSON.stringify(params))
  }
  assert.equal((await fresh.rpc('x.ai/models/list', {})).error.message, 'Initialize first')
  assert.equal((await fresh.rpc('initialize', { protocolVersion: 1 })).result.protocolVersion, 1)
  // The method genuinely does not exist: the shape of its params cannot change that.
  for (const params of [null, {}, { cwd, sessionId: 'bad' }, { cwd: 42 }]) {
    const reply = await call('session/load', params)
    assert.equal(reply.error?.code, -32601)
  }
  // Notifications are never answered, no matter how malformed their params: the only
  // line that follows them is the reply to the next request alone.
  for (const [method, params] of [
    ['session/new', null],
    ['session/resume', { cwd, sessionId: 'bad' }],
    ['session/load', { cwd }],
  ]) {
    write(undefined, method, params)
  }
  await delay(100)
  assert.equal((await call('x.ai/models/list', {})).result.currentModelId, 'lyon-default')
  // A cancel whose id is 0 is a request, not a notification: it is answered exactly
  // once. Its single answer arrives now; a second one would be read ahead of the next
  // request's reply below and fail that reply's own id check.
  // Empty optional fields have the right shape and are still accepted.
  const accepted = await call('session/new', { cwd, mcpServers: [], additionalDirectories: [] })
  assert.match(accepted.result.sessionId, /^[0-9a-f-]{36}$/)
  const healthy = accepted.result.sessionId
  write(0, 'session/cancel', { sessionId: healthy })
  assert.deepEqual(await next(), { jsonrpc: '2.0', id: 0, result: {} })
  // After all the rejected input, valid sessions still work.
  const promptId = ++seq
  write(promptId, 'session/prompt', { sessionId: healthy, prompt: [{ type: 'text', text: 'hi' }] })
  for (;;) {
    const msg = await next()
    if (msg.method === 'session/update') continue
    assert.equal(msg.id, promptId)
    assert.equal(msg.result.stopReason, 'end_turn')
    break
  }
  const resumed = await call('session/resume', { cwd, sessionId: healthy })
  assert.equal(resumed.error, undefined)
  // A session that does exist is not resumed on a malformed optional field either.
  for (const extra of [{ mcpServers: {} }, { additionalDirectories: 42 }]) {
    const reply = await call('session/resume', { cwd, sessionId: healthy, ...extra })
    assert.equal(reply.error?.code, -32602, JSON.stringify(extra))
    assert.equal(reply.result, undefined)
  }
  assert.ok((await call('session/resume', { cwd, sessionId: healthy, mcpServers: [], additionalDirectories: [] })).result)
})

test('R4-RM-08 followup: a malformed prompt for a busy session is invalid params; only a well-formed one meets the busy state', unix, async t => {
  const { start } = fixture(t, `
if [ "$(cat)" = run ]; then echo '{"type":"delta","text":"running"}'; sleep 30; fi
echo '{"type":"result","session":"saved","ok":true,"text":"done"}'`)
  const client = await start()
  const sessionId = await client.open()
  client.send('session/prompt', { sessionId, prompt: [{ type: 'text', text: 'run' }] })
  assert.equal((await client.next()).params.update.content.text, 'running')
  // The request itself is malformed: that is what the caller is told, not the state.
  for (const prompt of [{ type: 'image' }, 'a string', [{ type: 'text', text: ' ' }]]) {
    const reply = await client.rpc('session/prompt', { sessionId, prompt })
    assert.equal(reply.error?.code, -32602, JSON.stringify(prompt))
    assert.equal(reply.result, undefined)
  }
  // Well formed, and refused for the state it meets: a turn is already running.
  const conflict = await client.rpc('session/prompt', { sessionId, prompt: [{ type: 'text', text: 'again' }] })
  assert.equal(conflict.error?.code, -32603)
  assert.match(conflict.error.message, /Turn already running/)
  assert.deepEqual((await client.rpc('session/cancel', { sessionId })).result, {})
  const reply = await client.next()
  assert.equal(reply.error, undefined)
  assert.equal(reply.result.stopReason, 'cancelled')
  assert.equal((await client.prompt(sessionId, 'after')).result.stopReason, 'end_turn')
})

test('R4-RM-08 followup: one reader through EOF sees exactly one response per request id, and no update carries an id', unix, async t => {
  const root = mkdtempSync(join(tmpdir(), 'lyon-acp-eof-'))
  const cwd = join(root, 'work')
  mkdirSync(cwd)
  const cli = join(root, 'cli')
  writeFileSync(cli, `#!/bin/sh
if [ "$(cat)" = run ]; then echo '{"type":"delta","text":"running"}'; sleep 30; fi
echo '{"type":"result","session":"saved","ok":true,"text":"done"}'
`, { mode: 0o700 })
  const child = spawn(process.execPath, [bridge, cli], { cwd, env: { ...process.env, XDG_STATE_HOME: root } })
  let stderr = ''
  child.stderr.on('data', buf => { stderr += buf })
  const closed = new Promise(resolve => child.once('close', resolve))
  t.after(async () => {
    child.stdin.end()
    const timer = setTimeout(() => child.kill(), 2000)
    await closed
    clearTimeout(timer)
    rmSync(root, { recursive: true, force: true })
  })
  // The only reader of the bridge's stdout: every line it ever writes goes through
  // here, down to EOF, so a late or duplicate answer cannot slip past the test.
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]()
  const received = []
  const read = async () => {
    const { value, done } = await lines.next()
    if (done) return null
    const msg = JSON.parse(value)
    received.push(msg)
    return msg
  }
  const until = async predicate => {
    for (let msg; (msg = await read());) if (predicate(msg)) return msg
    return null
  }
  const sent = new Map()
  const request = (id, method, params) => {
    sent.set(id, (sent.get(id) ?? 0) + 1)
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n')
  }
  const notify = (method, params) => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params }) + '\n')

  request(1, 'initialize', { protocolVersion: 1 })
  assert.equal((await until(msg => msg.id === 1)).result.protocolVersion, 1)
  request(2, 'session/new', { cwd })
  const sessionId = (await until(msg => msg.id === 2)).result.sessionId
  request(0, 'session/cancel', { sessionId })
  request(3, 'session/new', null)
  request(4, 'session/load', {})
  assert.deepEqual(await read(), { jsonrpc: '2.0', id: 0, result: {} })
  assert.equal((await read()).error.code, -32602)
  assert.equal((await read()).error.code, -32601)
  for (const [method, params] of [['session/cancel', { sessionId }], ['session/new', null], ['session/load', {}]]) notify(method, params)
  request(5, 'session/prompt', { sessionId, prompt: [{ type: 'text', text: 'run' }] })
  assert.equal((await until(msg => msg.params?.update?.content?.text === 'running')).params.update.sessionUpdate, 'agent_message_chunk')
  request(6, 'session/cancel', { sessionId })
  request(7, 'session/prompt', { sessionId, prompt: [{ type: 'image' }] })
  assert.deepEqual(await read(), { jsonrpc: '2.0', id: 6, result: {} })
  assert.equal((await read()).error.code, -32602)
  assert.equal((await until(msg => msg.id === 5)).result.stopReason, 'cancelled')
  request(8, 'session/prompt', { sessionId, prompt: [{ type: 'text', text: 'done' }] })
  assert.equal((await until(msg => msg.id === 8)).result.stopReason, 'end_turn')
  // EOF: whatever the bridge still had to say is now in `received`.
  child.stdin.end()
  for (; await read(););
  assert.equal(await closed, 0, stderr)

  const answers = new Map()
  for (const msg of received) {
    if ('method' in msg) assert.equal('id' in msg, false, 'an agent message must not carry an id: ' + JSON.stringify(msg))
    else answers.set(msg.id, (answers.get(msg.id) ?? 0) + 1)
  }
  assert.deepEqual([...sent.values()].filter(count => count !== 1), [], 'this test must send each id exactly once')
  assert.deepEqual([...answers.keys()].sort((a, b) => a - b), [...sent.keys()].sort((a, b) => a - b), 'every request answered, and nothing else')
  for (const [id, count] of answers) assert.equal(count, 1, `request ${id} was answered ${count} times`)
})

test('envelope: invalid request ids never echoed or dispatched; later valid request survives', { timeout: 10000 }, async t => {
  const root = mkdtempSync(join(tmpdir(), 'lyon-envelope-'))
  const child = spawn(process.execPath, [bridge, process.execPath, 'agent', 'stdio'], {cwd:root,env:{...process.env,XDG_STATE_HOME:root}})
  cleanupBridge(t, child, root)
  const replies = createInterface({input:child.stdout})[Symbol.asyncIterator]()
  for (const id of ['true','{}','[]','1e500','1.3','9007199254740993','['.repeat(8000)+'0'+']'.repeat(8000)]) {
    child.stdin.write(`{"jsonrpc":"2.0","id":${id},"method":"initialize","params":{"protocolVersion":1}}\n`)
    const reply = JSON.parse((await replies.next()).value)
    assert.equal(reply.id, null)
    assert.equal(reply.error.code, -32600)
  }
  for (const id of [0,'key',-1]) {
    child.stdin.write(JSON.stringify({id,method:'initialize',params:{protocolVersion:1}})+'\n')
    const reply = JSON.parse((await replies.next()).value)
    assert.equal(reply.id,id)
    assert.equal(reply.result.protocolVersion,1)
  }
})
