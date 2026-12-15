import asyncio,sys,json,tempfile,subprocess,pathlib,socket,signal,secrets
async def run(binary,n):
    with socket.socket() as sock:
        sock.bind(('127.0.0.1',0));port=sock.getsockname()[1]
    users={str(i):secrets.token_hex(16) for i in range(n)}
    with tempfile.TemporaryDirectory() as d:
        env=dict(HOME=d,LYON_CLUSTER_USERS=json.dumps(users),LYON_CLUSTER_WORKERS=json.dumps({'w':secrets.token_hex(16)}))
        p=subprocess.Popen([binary,'serve','--bind',f'127.0.0.1:{port}','--max-jobs',str(n),'--max-pending',str(n),'--per-user','1'],env=env,cwd=d)
        sockets=[]
        try:
            async def connect():
                r,w=await asyncio.open_connection('127.0.0.1',port);sockets.append((r,w))
            for _ in range(100):
                try:await connect();break
                except ConnectionRefusedError:await asyncio.sleep(.02)
            for _ in range(1,n,100):await asyncio.gather(*(connect() for i in range(_,min(n,_+100))))
            assert len(sockets)==n
            async def request(i,path,data='',expected=200):
                r,w=sockets[i];method='POST' if data else 'GET'
                w.write(f'{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {users[str(i)]}\r\nContent-Length: {len(data)}\r\nContent-Type: application/json\r\n\r\n{data}'.encode())
                await w.drain();h=(await r.readuntil(b'\r\n\r\n')).decode().lower()
                assert int(h.split()[1])==expected,h
                length=int(h.split('content-length: ')[1].split('\r')[0]);body=await r.readexactly(length)
                if body:return json.loads(body)['id']
            ids=await asyncio.gather(*(request(i,'/jobs',json.dumps(dict(prompt=str(i)))) for i in range(n)))
            assert len(set(ids))==n
            assert await asyncio.gather(*(request(i,'/jobs/'+ids[i]) for i in range(n)))==ids
            await asyncio.gather(*(request(i,'/jobs/'+ids[i-1],expected=404) for i in range(n)))
            await request(0,'/jobs','{"prompt":"overflow"}',429)
            print('PASS',n,'authenticated users on concurrent connections, quota, owner reads and cross-user denials')
        finally:
            for r,w in sockets:w.close()
            p.send_signal(signal.SIGINT)
            try:p.wait(timeout=4)
            except subprocess.TimeoutExpired:p.kill();p.wait()
asyncio.run(asyncio.wait_for(run(pathlib.Path(sys.argv[1]).resolve(),int(sys.argv[2])),60))
