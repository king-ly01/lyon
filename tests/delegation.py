import asyncio
import json
import pathlib
import sys
import tempfile


async def verify(binary, n):
    prompts = [f'child-{i}' for i in range(n)]
    arrived = set()
    complete = asyncio.Event()
    errors = []

    async def respond(request):
        messages = request['messages']
        last = messages[-1]
        if last['content'] == 'parent':
            tools = {item['function']['name']: item['function'] for item in request['tools']}
            assert tools['delegate']['parameters']['properties']['tasks']['maxItems'] >= n
            call = dict(name='delegate', arguments=json.dumps(dict(tasks=prompts)))
            return dict(tool_calls=[dict(index=0, id='batch', type='function', function=call)]), 'tool_calls'
        if last['role'] == 'tool':
            assert last['tool_call_id'] == 'batch'
            assert json.loads(last['content']) == ['done-'+p for p in prompts]
            return dict(content='parent-complete'), 'stop'
        assert len(messages) == 2 and messages[0]['role'] == 'system' and not request.get('tools')
        prompt = last['content']
        assert prompt not in arrived and prompt in prompts
        arrived.add(prompt)
        if len(arrived) == n:
            complete.set()
        await asyncio.wait_for(complete.wait(), 45)
        return dict(content='done-'+prompt), 'stop'

    async def handle(reader, writer):
        try:
            h = await reader.readuntil(b'\r\n\r\n')
            length = int(h.lower().split(b'content-length: ')[1].split(b'\r')[0])
            delta, reason = await respond(json.loads(await reader.readexactly(length)))
            chunk = json.dumps(dict(choices=[dict(index=0, delta=delta, finish_reason=reason)]))
            data = f'data: {chunk}\n\ndata: [DONE]\n\n'.encode()
            writer.write(f'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {len(data)}\r\nConnection: close\r\n\r\n'.encode()+data)
            await writer.drain()
        except Exception as e:
            errors.append(repr(e))
        finally:
            writer.close()

    server = await asyncio.start_server(handle,'127.0.0.1',0,backlog=4096)
    async with server:
        with tempfile.TemporaryDirectory() as tmp:
            port = server.sockets[0].getsockname()[1]
            env = dict(HOME=tmp, PATH='/usr/bin:/bin', LYON_RUST_MODEL='test',
                       LYON_RUST_BASE_URL=f'http://127.0.0.1:{port}/v1')
            proc = await asyncio.create_subprocess_exec(binary,'-p','parent','--agents',str(n),'-j',str(n),
                                                        env=env,cwd=tmp,stdout=-1,stderr=-1)
            try:
                out, err = await asyncio.wait_for(proc.communicate(), 70)
            finally:
                if proc.returncode is None:
                    proc.kill()
                    await proc.wait()
            assert proc.returncode == 0 and not errors and out.strip() == b'parent-complete', (err,errors[:2],len(arrived))
            assert complete.is_set() and len(arrived) == n
            print(f'PASS {n} concurrent child requests, independent contexts, ordered results and private output')


if __name__ == '__main__':
    asyncio.run(verify(pathlib.Path(sys.argv[1]).resolve(), int(sys.argv[2])))
