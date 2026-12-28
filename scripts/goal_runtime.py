"""Local supervisor runtime. The supervisor (not a model) owns the db, route
allowlist, tools, costs in integer micro-units and permission callbacks.
Open a different db per goal; interrupted calls are never automatically replayed.
"""
import collections
import concurrent.futures as futures
import hashlib
import json
import math
from pathlib import Path
import random
import sqlite3
import threading
import time


def whole(n):
    return type(n) is int and n >= 0


class Goal:
    def __init__(self, path, *, limit=None, fallback=5000, money=None, deadline=None, now=time.time):
        if not whole(fallback) or any(v is not None and not whole(v) for v in [limit,money]):
            raise ValueError('invalid budget')
        if deadline is not None and not math.isfinite(deadline):
            raise ValueError('invalid deadline')
        self.now = now
        self.batch_lock = threading.Lock()
        self.lock = threading.RLock()
        self.db = sqlite3.connect(path, isolation_level=None, check_same_thread=False)
        self.db.executescript('''
            CREATE TABLE IF NOT EXISTS goal(k INTEGER PRIMARY KEY, cap INTEGER, money INTEGER,
                deadline REAL, calls INTEGER, spent INTEGER, state TEXT, checkpoint INTEGER);
            CREATE TABLE IF NOT EXISTS claims(id TEXT PRIMARY KEY, cost INTEGER, state TEXT);
            CREATE TABLE IF NOT EXISTS progress(seq INTEGER PRIMARY KEY, kind TEXT, fingerprint TEXT UNIQUE);
            CREATE TABLE IF NOT EXISTS diagnostics(kind TEXT PRIMARY KEY, amount INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS notices(seq INTEGER PRIMARY KEY, source TEXT, body TEXT);
        ''')
        self.db.execute("INSERT OR IGNORE INTO goal VALUES(1,?,?,?,0,0,'ready',0)",
                        (fallback if limit is None else limit,money,deadline))
        self.reads = {}

    def snapshot(self):
        with self.lock:
            c = self.db.execute('SELECT * FROM goal WHERE k=1')
            return dict(zip((d[0] for d in c.description), c.fetchone()))

    def reserve(self, ids, cost):
        if not whole(cost) or not ids or not all(isinstance(i,str) and i.strip() for i in ids):
            raise ValueError('invalid reservation')
        with self.lock, self.db:
            self.db.execute('BEGIN IMMEDIATE')
            g = self.snapshot()
            if g['state'] != 'ready':
                return g['state']
            if len(set(ids)) != len(ids) or any(self.db.execute('SELECT 1 FROM claims WHERE id=?',(i,)).fetchone() for i in ids):
                return 'duplicate'
            if self.db.execute("SELECT 1 FROM claims WHERE state='claimed' LIMIT 1").fetchone():
                return 'in_flight'
            n = len(ids)
            reason = None
            if g['deadline'] is not None and self.now() >= g['deadline']:
                reason = 'deadline'
            elif g['calls']+n > g['cap']:
                reason = 'limit'
            elif g['money'] is not None and g['spent']+cost*n > g['money']:
                reason = 'money'
            if reason:
                self.db.execute('UPDATE goal SET state=? WHERE k=1',(reason,))
                return reason
            self.db.executemany("INSERT INTO claims VALUES(?,?,'claimed')",[(i,cost) for i in ids])
            self.db.execute('UPDATE goal SET calls=calls+?,spent=spent+? WHERE k=1',(n,cost*n))
            return 'reserved'

    def settle(self, token, successful, *, unsent=False):
        with self.lock, self.db:
            self.db.execute('BEGIN IMMEDIATE')
            row = self.db.execute("SELECT cost FROM claims WHERE id=? AND state='claimed'",(token,)).fetchone()
            if not row:
                raise ValueError('unknown or settled claim')
            if unsent:
                self.db.execute('DELETE FROM claims WHERE id=?',(token,))
                self.db.execute('UPDATE goal SET calls=calls-1,spent=spent-? WHERE k=1',row)
            else:
                self.db.execute('UPDATE claims SET state=? WHERE id=?',('done' if successful else 'failed', token))
                if successful:
                    self.db.execute('UPDATE goal SET checkpoint=checkpoint+1 WHERE k=1')

    def stop(self, reason):
        if reason not in ('cancelled','turn_end','waiting_quota'):
            raise ValueError('unknown stop reason')
        with self.lock:
            self.db.execute("UPDATE goal SET state=? WHERE state='ready' OR (?='cancelled' AND state IN ('turn_end','waiting_quota'))",(reason,reason))

    def resume(self, *, manual=False):
        with self.lock, self.db:
            self.db.execute('BEGIN IMMEDIATE')
            if self.db.execute("SELECT 1 FROM claims WHERE state='claimed'").fetchone():
                raise ValueError('reconcile interrupted claims before resuming')
            if self.snapshot()['state'] in ('turn_end','waiting_quota') or (manual and self.snapshot()['state']=='cancelled'):
                self.db.execute("UPDATE goal SET state='ready'")
            return self.snapshot()

    def state(self):
        with self.lock:
            self.db.execute("UPDATE goal SET state='deadline' WHERE state IN ('ready','waiting_quota') AND deadline<=?", (self.now(),))
            return self.snapshot()['state']

    def wait(self, completion, timeout, **options):
        if not 0 <= timeout <= 600:
            raise ValueError('timeout range')
        end = time.monotonic() + timeout
        while self.state() == 'ready':
            remaining = max(0, end-time.monotonic())
            result = completion.wait(min(.1,remaining), **options)
            if result != 'timeout' or remaining <= .1:
                return result
        return self.state()

    def notice(self, text):
        with self.lock:
            self.db.execute("INSERT INTO notices(source,body) VALUES('supervisor',?)",(text,))

    def replay_notices(self):
        return self.db.execute('SELECT source,body FROM notices ORDER BY seq').fetchall()

    def progress(self, kind, path, content, *, patch=''):
        if kind not in ('file','patch','test') or not content.strip():
            return False
        if kind=='test' and (not path.strip() or content not in (b'PASS', b'FAIL') or not patch):
            return False
        name = path if kind=='test' else str(Path(path).resolve())
        digest = hashlib.sha256(json.dumps([kind,name,patch if kind=='test' else '']).encode()+content).hexdigest()
        with self.lock:
            added=bool(self.db.execute('INSERT OR IGNORE INTO progress(kind,fingerprint) VALUES(?,?)',(kind,digest)).rowcount)
            if not added:
                self.metric('repeats',1)
            return added

    def read(self, path, allowed):
        """Return bytes on first two visits; a content reference thereafter."""
        path = Path(path).resolve(strict=True)
        with self.lock:
            if not allowed(path):
                self.reads.pop(path,None)
                raise PermissionError('read revoked')
            with path.open('rb') as f:
                digest = hashlib.file_digest(f,'sha256').hexdigest()
                old,count = self.reads.get(path,(None,0))
                count = count+1 if old==digest else 1
                self.reads[path] = (digest,count)
                if count >= 3:
                    return {'reuse':digest}
                f.seek(0)
                data=f.read()
                if hashlib.sha256(data).hexdigest()!=digest:
                    self.reads.pop(path,None)
                    raise OSError('changed during read')
                return data

    def metric(self, kind, amount):
        if kind not in ('model_ms','tool_ms','repeats') or not whole(amount):
            raise ValueError('numeric diagnostic required')
        with self.lock:
            self.db.execute('INSERT INTO diagnostics VALUES(?,?) ON CONFLICT(kind) DO UPDATE SET amount=amount+excluded.amount',(kind,amount))

    def doctor(self):
        with self.lock:
            status = self.snapshot()
            last = self.db.execute('SELECT seq,kind FROM progress ORDER BY seq DESC LIMIT 1').fetchone()
            stats = dict.fromkeys(('tool_ms','model_ms','repeats'),0)
            stats.update(self.db.execute('SELECT kind,amount FROM diagnostics'))
            return dict(status=status['state'],checkpoint=status['checkpoint'],last_change=last,**stats)

    def batch(self, requests, tools, authorize, cost=1):
        with self.batch_lock:
            return self._batch(requests,tools,authorize,cost)

    def _batch(self, requests, tools, authorize, cost):
        """Entries are (unique id, tool, dict); registered tools are (read_only, validate, run)."""
        if len(requests)>32:
            return ['over_batch']*len(requests)
        results = [None]*len(requests)
        ids = collections.Counter(r[0] for r in requests if isinstance(r[0],str))
        todo=[]
        for j,(key,tool,args) in enumerate(requests):
            if not isinstance(key,str) or not key.strip() or ids[key]!=1:
                results[j]='invalid_id'
            elif not isinstance(tool,str) or tool not in tools:
                results[j]='unknown_tool'
            elif not isinstance(args,dict) or not tools[tool][1](args):
                results[j]='invalid_args'
            elif not authorize(tool,args):
                results[j]='denied'
            elif self.db.execute('SELECT 1 FROM claims WHERE id=?',(key,)).fetchone():
                results[j]='duplicate'
            else:
                todo.append(j)
        if not todo:
            return results
        admitted=self.reserve([requests[j][0] for j in todo],cost)
        if admitted!='reserved':
            for j in todo:
                results[j]=admitted
            return results

        def execute(j):
            key,tool,args=requests[j]
            try:
                state=self.state()
                if state=='ready':
                    allowed=authorize(tool,args)
                    state=self.state() if allowed else 'denied'
                if state!='ready':
                    results[j]=state
                    self.settle(key,False,unsent=True)
                    return
                started=self.now()
                try:
                    results[j]=tools[tool][2](args)
                finally:
                    self.metric('tool_ms',max(0,round(1000*(self.now()-started))))
            except Exception:
                results[j]='tool_failed'
                self.settle(key,False)
            else:
                self.settle(key,True)

        with futures.ThreadPoolExecutor(max_workers=8) as pool:
            pending=[]
            for j in todo:
                if tools[requests[j][1]][0]:
                    pending.append(pool.submit(execute,j))
                else:
                    for task in pending:
                        task.result()
                    pending.clear()
                    execute(j)
            for task in pending:
                task.result()
        return results


class Completion:
    def __init__(self):
        self.cv=threading.Condition()
        self.tasks={}
        self.cancelled=False

    def update(self,key,done=False):
        with self.cv:
            self.tasks[key]=done or self.tasks.get(key,False)
            self.cv.notify_all()

    def cancel(self):
        with self.cv:
            self.cancelled=True
            self.cv.notify_all()

    def wait(self,timeout,*,all_tasks=False,keys=None):
        if not 0<=timeout<=600:
            raise ValueError('timeout range')
        with self.cv:
            wanted=set(self.tasks if keys is None else keys)
            if not wanted or not wanted<=self.tasks.keys():
                return 'no_task'
            ready=all if all_tasks else any
            ok=self.cv.wait_for(lambda:self.cancelled or ready(self.tasks[k] for k in wanted),timeout)
            return 'cancelled' if self.cancelled else 'done' if ok else 'timeout'


class Routes:
    """Each key: (account, protocol, origin, model). No secrets in route keys."""
    def __init__(self, trusted, profiles, environment, *, ceiling=10, now=time.time, jitter=random.uniform):
        self.lock=threading.Lock()
        self.now,self.jitter,self.ceiling=now,jitter,ceiling
        self.routes={}
        self.health={}
        self.capabilities={}
        for role in ('plan','execute','review'):
            chain=tuple(profiles.get(role,environment.get(role,())))
            if any(k not in trusted.get(role,()) or len(k)!=4 for k in chain):
                raise PermissionError('route not approved for role')
            self.routes[role]=chain

    def supports(self,role,key,feature,*,learn=None):
        if key not in self.routes[role]:
            raise PermissionError('route not approved for role')
        with self.lock:
            if learn is not None:
                if type(learn) is not bool:
                    raise ValueError('expected boolean')
                self.capabilities[key,feature]=learn
            return self.capabilities.get((key,feature))

    def acquire(self,role):
        with self.lock:
            for key in self.routes[role]:
                s=self.health.setdefault(key,dict(active=0,cap=1,until=0,failures=0))
                if s['active']<s['cap'] and self.now()>=s['until']:
                    s['active']+=1
                    return key
        return None

    def release(self,key,success):
        with self.lock:
            s=self.health[key]
            if not s['active']:
                raise ValueError('no active request')
            s['active']-=1
            # Local preparation, admission or cancellation before the send
            # must neither penalize a provider nor count as a success.
            if success is None:
                return
            if not success:
                s['cap']=max(1,s['cap']//2)
                s['failures']+=1
                s['until']=self.now()+self.jitter(.5,1.5)*2**min(s['failures'],8)
            elif self.now()>=s['until']:
                s['cap']=min(self.ceiling,s['cap']+1)
                s['failures']=0

    def request(self,role,goal,token,cost,prepare,send,*,retry=True):
        """Prepare before charging. Send returns (success, reply, retryable).
        The same goal budget must be given to compression, parent and workers.
        """
        ok,last=False,'no_route'
        for i in range(len(self.routes[role]) if retry else 1):
            key=self.acquire(role)
            if key is None:
                break
            ok=None
            try:
                payload=prepare(key)
                claim=f'{token}:{i}'
                status=goal.reserve([claim],cost)
                if status!='reserved':
                    return False,status
                status=goal.state()
                if status!='ready':
                    goal.settle(claim, False, unsent=True)
                    return False,status
                started=self.now()
                ok=False
                try:
                    ok,last,again=send(key,payload)
                finally:
                    goal.settle(claim,ok)
                    goal.metric('model_ms',max(0,round(1000*(self.now()-started))))
                if ok or not again:
                    break
            finally:
                self.release(key,ok)
        return ok,last

    def wait(self,role,goal,probe,sleep,seconds=10800):
        """Probe only, never submit a tool. Sleep returns True on cancellation."""
        end=self.now()+seconds
        goal.stop('waiting_quota')
        while goal.state()=='waiting_quota' and self.now()<end:
            delay=min(300,end-self.now())
            deadline=goal.snapshot()['deadline']
            if deadline is not None:
                delay=max(0,min(delay,deadline-goal.now()))
            if sleep(delay):
                goal.stop('cancelled')
                break
            if self.now()>=end or goal.state()!='waiting_quota':
                break
            key=self.acquire(role)
            if key is not None:
                ok=False
                try:
                    ok=probe(key)
                finally:
                    self.release(key,ok)
                if ok:
                    return goal.resume()['state']
        return goal.state()


class Pipeline:
    """Supervisor invokes trusted, distinct planner/executor/reviewer callbacks."""
    def __init__(self,planner,executor,reviewer,*,returns=2):
        if len({planner,executor,reviewer})!=3 or not whole(returns) or returns>5:
            raise ValueError('distinct roles and bounded returns required')
        self.plan,self.execute,self.review=planner,executor,reviewer
        self.returns=returns
        self.busy=threading.Lock()

    def run(self,goal,mode):
        if mode not in ('fanout','pipeline','review_loop') or not self.busy.acquire(False):
            raise ValueError('invalid or nested run')
        try:
            nodes=list(self.plan(goal))
            if not 1<=len(nodes)<=32 or len(set(nodes))!=len(nodes):
                raise ValueError('invalid nodes')
            def one(node,previous=None):
                feedback=None
                for _ in range(1+(self.returns if mode=='review_loop' else 0)):
                    candidate=self.execute(node,previous,feedback)
                    verdict,feedback=self.review(node,candidate)
                    if verdict=='PASS' and feedback and candidate:
                        return ('passed',candidate)
                    if verdict!='RETURN' or not feedback:
                        break
                return ('escalate',None)
            if mode=='fanout':
                with futures.ThreadPoolExecutor(max_workers=8) as pool:
                    return list(pool.map(one,nodes))
            rows=[]
            for node in nodes:
                rows.append(one(node,rows[-1][1] if rows and mode=='pipeline' else None))
                if rows[-1][0]!='passed':
                    break
            return rows
        finally:
            self.busy.release()


class Status:
    """Render a live timer on the same line; transcript changes only on new facts."""
    def __init__(self,goal,now=time.monotonic):
        self.goal,self.now=goal,now
        self.start=self.last=now()
        self.sent=self.phase=None

    def update(self,step,waiting,next_step,action=False,fact=''):
        now=self.now()
        phase=(step,waiting,next_step,action)
        frame=f'{self.goal} | {step} | 等待:{waiting} | {int(now-self.start)}s | 下一步:{next_step} | 需操作:{"是" if action else "否"}'
        emit=phase!=self.phase or (fact and fact!=self.sent and now-self.last>=60)
        if emit:
            self.last,self.phase,self.sent=now,phase,fact
        return frame,(frame+' '+fact if emit else None)

if __name__=='__main__':
    import sys
    if len(sys.argv)!=4 or sys.argv[2:]!=['/doctor','turn'] or not Path(sys.argv[1]).is_file():
        sys.exit('usage: goal_runtime.py EXISTING_GOAL_DB /doctor turn')
    db=sqlite3.connect(Path(sys.argv[1]).resolve().as_uri()+'?mode=ro',uri=True)
    try:
        goal=Goal.__new__(Goal)
        goal.lock,goal.db=threading.RLock(),db
        db.execute('BEGIN')
        print(json.dumps(goal.doctor()))
    finally:
        db.close()
