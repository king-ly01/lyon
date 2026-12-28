import sys, tempfile, subprocess, unittest, threading, time
from pathlib import Path
from goal_runtime import Goal, Routes, Completion, Status, Pipeline


class Runtime(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root=Path(tmp.name)
        self.clock=0

    def goal(self,name='db',**options):
        g=Goal(self.root/name,now=lambda:self.clock,**options)
        self.addCleanup(g.db.close)
        return g

    def test_limits(self):
        for option,stop in [({'limit':2},'limit'),({'money':4},'money'),({'deadline':2},'deadline')]:
            g=self.goal(stop,**option)
            self.clock=0
            for i in range(2):
                self.assertEqual(g.reserve([str(i)],2),'reserved'); g.settle(str(i),True);self.clock+=1
            self.assertEqual(g.reserve(['x','y'],2),stop)
            row=self.goal(stop,limit=9999).resume(manual=True)
            self.assertEqual((row['state'],row['calls'],row['spent'],row['checkpoint']),(stop,2,4,2))
        for limit in (256,5000):
            g=self.goal(str(limit),**({'fallback':256} if limit==256 else {}))
            self.assertEqual(g.reserve([str(i) for i in range(limit)],1),'reserved')
            for i in range(limit):g.settle(str(i),True)
            self.assertEqual(g.reserve(['over'],1),'limit')
            self.assertEqual(self.goal(str(limit)).snapshot()['calls'],limit)

    def test_resume_512(self):
        for i in range(4):
            g=self.goal(limit=512,money=1024,deadline=1000);g.resume()
            for j in range(128*i,128*(i+1)):
                self.assertEqual(g.reserve([str(j)],2),'reserved');g.settle(str(j),True)
                self.assertTrue(g.progress('patch','f',str(j).encode()))
            g.stop('turn_end')
            self.assertEqual(g.snapshot()['checkpoint'],128*(i+1))
        self.assertEqual(g.resume()['spent'],1024)
        self.assertEqual(g.reserve(['513'],1),'limit')

    def test_crash(self):
        code='from goal_runtime import Goal;import sys,os;g=Goal(sys.argv[1]);g.reserve(["x"],1);g.settle("x",True);g.reserve(["y"],2);os._exit(9)'
        self.assertEqual(subprocess.run([sys.executable,'-B','-c',code,str(self.root/'db')],cwd=Path(__file__).parent).returncode,9)
        g=self.goal();self.assertEqual(g.snapshot()['checkpoint'],1)
        with self.assertRaises(ValueError):g.resume()
        self.assertEqual(g.reserve(['new'],1),'in_flight');self.assertEqual(g.reserve(['y'],2),'duplicate');g.settle('y',False);g.stop('cancelled')
        self.assertEqual(self.goal().resume()['state'],'cancelled')
        self.assertEqual(g.resume(manual=True)['checkpoint'],1)
        self.assertEqual(g.reserve(['x'],1),'duplicate')

    def test_progress(self):
        g=self.goal();p=self.root/'a';p.write_bytes(b'abc');q=self.root/'b';q.symlink_to(p)
        self.assertFalse(g.progress('file',p,b''));self.assertFalse(g.progress('exit',p,b'0'))
        self.assertTrue(g.progress('file',p,b'abc'));self.assertFalse(g.progress('file',q,b'abc'))
        for patch in ['a','b']:
            self.assertTrue(g.progress('test','named',b'FAIL',patch=patch));self.assertFalse(g.progress('test','named',b'FAIL',patch=patch))
        for path in [p,q]:self.assertEqual(g.read(path,lambda p:True),b'abc')
        self.assertIn('reuse',g.read(q,lambda p:True));p.write_bytes(b'XYZ');self.assertEqual(g.read(p,lambda p:True),b'XYZ')
        with self.assertRaises(PermissionError):g.read(p,lambda p:False)
        self.assertEqual(g.read(q,lambda p:True),b'XYZ');self.assertEqual(g.snapshot()['calls'],0)

    def test_batch(self):
        g=self.goal();written=[];threads=set();barrier=threading.Barrier(8)
        def read(a):
            threads.add(threading.get_ident());barrier.wait(timeout=5);return a['i']
        tools={'read':(True,lambda x:'i' in x,read),'write':(False,lambda x:'i' in x,lambda a:written.append(a['i']) or 'ok')}
        def run(rows):return g.batch(rows,tools,lambda name,a:a['i']>=0)
        for n in [8,32,33]:
            self.assertEqual(run([(f'{n}-{i}','read',{'i':i}) for i in range(n)]),list(range(n)) if n<=32 else ['over_batch']*33)
        self.assertGreaterEqual(len(threads),8)
        self.assertEqual(run([('a','write',{'i':1})]),['ok'])
        self.assertEqual(run([('a','write',{'i':2}),('','read',{}),('b','missing',{}),('c','write',{}),('d','write',{'i':-1}),('e','read',{}),('e','read',{})]),['duplicate','invalid_id','unknown_tool','invalid_args','denied','invalid_id','invalid_id'])
        self.assertEqual(run([(str(j),'write',{'i':j}) for j in range(2,9)]),['ok']*7)
        self.assertEqual(written,list(range(1,9)))
        tools['stop']=(False,lambda a:True,lambda a:g.stop('cancelled'))
        self.assertEqual(run([('x','stop',{'i':1}),('y','write',{'i':9})]),[None,'cancelled']);self.assertEqual(written[-1],8)

    def test_wait(self):
        c=Completion();g=self.goal();self.assertEqual(g.wait(c,600),'no_task')
        c.update('one');c.update('two');self.assertEqual(g.wait(c,0),'timeout')
        c.update('one',True);self.assertEqual(g.wait(c,60),'done');self.assertEqual(g.wait(c,0,all_tasks=True),'timeout')
        self.assertEqual(g.wait(c,0,keys=['two']),'timeout');c.update('two',True);self.assertEqual(g.wait(c,600,all_tasks=True),'done')
        c.update('three');timer=threading.Timer(.02,c.cancel);timer.start();self.assertEqual(g.wait(c,600,keys=['three']),'cancelled');timer.join()
        self.assertEqual(g.snapshot()['calls'],0)

    def routes(self):
        self.a=('a','chat','local','m');self.b=('b','chat','local','m')
        r=Routes({'execute':[self.a,self.b]},{'execute':[self.a,self.b]},{'execute':[self.b]},now=lambda:self.clock,jitter=lambda a,b:.7)
        return r

    def test_bursts(self):
        for n in [1,2,4,8,10]:
            r=self.routes();keys=[r.acquire('execute') for _ in range(n)]
            self.assertEqual(keys[:2],[self.a,self.b][:n]);self.assertFalse(any(keys[2:]))
            r.release(self.a,False)
            if n>1:r.release(self.b,True)
            self.assertEqual(r.acquire('execute'),self.b)
            self.clock+=2;self.assertEqual(r.acquire('execute'),self.a);r.release(self.a,True)
            self.assertEqual(r.health[self.a]['cap'],2)
        with self.assertRaises(PermissionError):Routes({}, {'review':[self.a]}, {})

    def test_quota(self):
        r=self.routes();g=self.goal();sleeps=[]
        def sleep(n):sleeps.append(n);self.clock+=n
        self.assertEqual(r.wait('execute',g,lambda k:False,sleep),'waiting_quota');self.assertEqual(sleeps,[300]*36)
        self.assertEqual(self.goal().snapshot()['state'],'waiting_quota')
        self.assertEqual(r.wait('execute',g,lambda k:True,sleep),'ready')
        self.assertEqual(r.wait('execute',g,lambda k:True,sleep,0),'waiting_quota');self.assertEqual(len(sleeps),37)
        self.assertEqual(r.wait('execute',g,lambda k:True,lambda n:True),'cancelled')

    def test_status(self):
        s=Status('goal',lambda:self.clock);events=[]
        for i in range(181):
            self.clock=i;frame,msg=s.update('request','model','check',fact='start' if i<30 else 'sent')
            self.assertIn(f'{i}s',frame)
            if msg:events.append(i)
        self.assertEqual(events,[0,60]);self.assertIn('需操作:是',s.update('blocked','owner','retry',True)[1])
        g=self.goal();g.notice('retry');self.assertEqual(self.goal().replay_notices(),[('supervisor','retry')])

    def test_roles(self):
        calls=[]
        def execute(n,prev,feedback):
            with self.assertRaises(ValueError):p.run('nested','pipeline')
            calls.append(n);return (prev or '')+n
        p=Pipeline(lambda goal:['a','b'],execute,lambda n,v:('PASS','verified'))
        self.assertEqual(p.run('g','fanout'),[('passed','a'),('passed','b')])
        self.assertEqual(p.run('g','pipeline')[-1],('passed','ab'))
        p=Pipeline(lambda goal:['a','b'],execute,lambda n,v:('RETURN','failed'));calls.clear()
        self.assertEqual(p.run('g','review_loop'),[('escalate',None)]);self.assertEqual(calls,['a']*3)

    def test_feedback(self):
        g=self.goal(limit=3,money=9);r=self.routes();sent=[]
        def send(key,payload):
            self.clock+=1;sent.append(key);return key==self.b,'reply',True
        with self.assertRaises(ValueError):r.request('execute',g,'parent',3,lambda k:int('bad'),send)
        self.assertEqual(g.snapshot()['spent'],0);self.clock+=10
        self.assertEqual(r.request('execute',g,'parent',3,str,send),(True,'reply'))
        self.assertEqual(sent,[self.a,self.b]);self.assertEqual(g.snapshot()['spent'],6)
        self.clock+=10
        self.assertFalse(r.request('execute',g,'compression',3,str,send,retry=False)[0]);self.assertEqual(len(sent),3)
        self.assertEqual(r.request('execute',self.goal(),'child',3,str,send),(False,'limit'))
        self.assertEqual(g.snapshot()['spent'],9)

    def test_doctor(self):
        import json
        g=self.goal();g.progress('file','secret-path',b'secret-body');g.progress('file','secret-path',b'secret-body')
        def call(args):self.clock+=3
        g.batch([('secret-id','test',{})],{'test':(False,lambda a:True,call)},lambda *a:True)
        g.stop('cancelled')
        raw=subprocess.check_output([sys.executable,'-B',str(Path(__file__).with_name('goal_runtime.py')),str(self.root/'db'),'/doctor','turn'])
        self.assertNotIn(b'secret',raw);self.assertEqual(json.loads(raw),dict(status='cancelled',last_change=[1,'file'],checkpoint=1,tool_ms=3000,model_ms=0,repeats=1))

    def test_gate_recheck(self):
        for reason in ('deadline','cancelled'):
            self.clock=0
            goal=self.goal(reason,deadline=10)
            checks=[]
            def authorize(*args):
                checks.append(1)
                if len(checks)==2:
                    if reason=='deadline':self.clock=10
                    else:goal.stop(reason)
                return True
            writes=[]
            self.assertEqual(goal.batch([('a','w',{})],{'w':(False,lambda a:True,writes.append)},authorize),[reason])
            self.assertEqual(writes,[])
            row=self.goal(reason).snapshot()
            self.assertEqual((row['state'],row['calls'],row['spent']),(reason,0,0))

    def test_wait_budget(self):
        g=self.goal(deadline=12)
        r=self.routes()
        def sleep(n):self.clock+=n
        self.assertEqual(r.wait('execute',g,self.fail,sleep),'deadline')
        self.assertEqual(self.clock,12)
        c=Completion();c.update('a');g=self.goal('second')
        t=threading.Timer(.02,lambda:g.stop('cancelled'));t.start()
        self.assertEqual(g.wait(c,600),'cancelled');t.join()
        self.assertEqual(g.snapshot()['calls'],0)

    def test_cache_isolation(self):
        keys=[('a','chat','host','m'),('a','chat','host','n'),('a','other','host','m'),('a','chat','host2','m')]
        rules={'execute':keys}
        r=Routes(rules,{},rules,now=lambda:self.clock,jitter=lambda a,b:1)
        first=r.acquire('execute');r.supports('execute',first,'effort',learn=False);r.release(first,False)
        self.assertEqual(r.acquire('execute'),keys[1]);r.release(keys[1],True)
        for k in keys[1:]:self.assertIsNone(r.supports('execute',k,'effort'))
        with self.assertRaises(PermissionError):r.supports('review',first,'effort')
        self.clock=5;self.assertEqual(r.acquire('execute'),first)
        self.assertFalse(r.supports('execute',first,'effort'));r.release(first,True)

    def test_local_refusals_are_not_provider_feedback(self):
        goal = self.goal(limit=0)
        routes = self.routes()
        with self.assertRaises(ValueError):
            routes.request('execute', goal, 'bad', 1, lambda _: int('bad'), self.fail)
        self.assertEqual(routes.health[self.a], dict(active=0, cap=1, until=0, failures=0))
        self.assertEqual(routes.request('execute', goal, 'capped', 1, str, self.fail), (False, 'limit'))
        self.assertEqual(routes.health[self.a], dict(active=0, cap=1, until=0, failures=0))
        self.assertNotIn(self.b, routes.health)
        self.assertEqual(goal.snapshot()['spent'], 0)

    def test_unsent_recheck_after_reserve(self):
        goal = self.goal(limit=2, money=6)
        reserve = goal.reserve
        def interrupt(ids, cost):
            result = reserve(ids, cost)
            goal.stop('cancelled')
            return result
        goal.reserve = interrupt
        self.assertEqual(self.routes().request('execute', goal, 'child', 3, str, lambda *_: self.fail('cancelled call sent')), (False, 'cancelled'))
        saved = self.goal().snapshot()
        self.assertEqual((saved['calls'], saved['spent'], saved['state']), (0, 0, 'cancelled'))
