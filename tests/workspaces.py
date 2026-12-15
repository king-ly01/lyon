import asyncio
import json
import pathlib
import sys
import tempfile


async def verify(binary, count):
    completed = set()
    errors = []

    def answer(body):
        messages = body['messages']
        name = messages[0]['content']
        assert name.startswith('task-') and name[5:].isdigit()
        outputs = [m['content'] for m in messages if m['role'] == 'tool']
        if not outputs:
            tool = 'write_file'
            args = dict(path='test.sh', content=f'test "$(cat id)" = "{name}"\n')
        elif len(outputs) == 1:
            tool = 'write_file'
            args = dict(path='id', content=name)
        elif len(outputs) == 2:
            tool = 'shell'
            args = dict(command='sh test.sh && cat id')
        else:
            result = json.loads(outputs[-1])
            assert result['status'] == 0 and result['stdout'] == name, result
            assert name not in completed
            completed.add(name)
            return dict(content=name), 'stop'
        function = dict(name=tool, arguments=json.dumps(args))
        return dict(tool_calls=[dict(index=0, type='function', id=str(len(outputs)), function=function)]), 'tool_calls'

    async def model(reader, writer):
        try:
            while not reader.at_eof():
                headers = await reader.readuntil(b'\r\n\r\n')
                length = int(headers.lower().split(b'content-length: ')[1].split(b'\r')[0])
                delta, reason = answer(json.loads(await reader.readexactly(length)))
                chunk = json.dumps(dict(choices=[dict(index=0, delta=delta, finish_reason=reason)]))
                data = f'data: {chunk}\n\ndata: [DONE]\n\n'.encode()
                writer.write(f'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {len(data)}\r\n\r\n'.encode()+data)
                await writer.drain()
        except asyncio.IncompleteReadError as e:
            if e.partial:
                errors.append(e)
        except Exception as e:
            errors.append(e)
        finally:
            writer.close()

    server = await asyncio.start_server(model, '127.0.0.1', 0, backlog=4096)
    async with server:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            port = server.sockets[0].getsockname()[1]
            env = dict(HOME=tmp, PATH='/usr/bin:/bin', LYON_RUST_MODEL='test',
                       LYON_RUST_BASE_URL=f'http://127.0.0.1:{port}/v1')
            (root/'tasks').write_text(''.join(f'task-{n}\n' for n in range(1, count+1)))
            cmd = [binary, '--batch', 'tasks', '--workspaces', 'work', '--allow-write', '--allow-shell', '-j', str(min(count, 128))]
            proc = await asyncio.create_subprocess_exec(*cmd, cwd=tmp, env=env, stdout=-1, stderr=-1)
            try:
                out, err = await asyncio.wait_for(proc.communicate(), 180)
            finally:
                if proc.returncode is None:
                    proc.kill()
                    await proc.wait()
            rows = [json.loads(line) for line in out.splitlines()]
            assert not errors and proc.returncode == 0, (errors[:2], err, [r for r in rows if 'error' in r][:2])
            assert len(rows) == len(completed) == len({r['session'] for r in rows}) == count
            for row in rows:
                path = root/'work'/str(row['line'])/'id'
                assert path.read_text() == row['text'] == f"task-{row['line']}"
            assert not (root/'id').exists()
            print(f'PASS {count} independent workspaces, writes, shell checks, sessions and replies')


if __name__ == '__main__':
    asyncio.run(verify(pathlib.Path(sys.argv[1]).resolve(), int(sys.argv[2])))
