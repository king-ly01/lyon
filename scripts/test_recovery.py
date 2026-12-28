import concurrent.futures
import json
import os
from pathlib import Path
import random
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
from task_ledger import Ledger


class Recovery(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.path = self.home/'state.db'
        self.db = self.open()
        self.addCleanup(lambda: self.db.db.close())

    def open(self):
        return Ledger(self.path,['reviewer'])

    def load(self,n):
        f = self.home/'input.csv'
        f.write_text('编号\n'+''.join(f'{i}\n' for i in range(n)))
        self.db.load(f)

    def approve(self,key,version=0):
        self.db.move(key,version,'worker','start')
        self.db.move(key,version+1,'worker','submit','hash'+key,'report')
        self.db.move(key,version+2,'reviewer','pass','hash'+key,'checked',0,'PASS','log')

    def test_supplement_136_and_reconnect(self):
        self.load(2)
        self.approve('0')
        self.approve('1')
        self.assertEqual(self.db.counts(),{'passed':2})
        for i in range(136):
            v = 3+4*i
            self.db.move('0',v,'reviewer','return','hash0','supplement #3783')
            self.assertEqual(self.db.counts(),{'passed':1,'returned':1})
            with self.assertRaises(ValueError):
                self.db.finish('reviewer','passed','premature')
            self.approve('0',v+1)
        events = self.db.unread('a',1000)
        self.assertEqual(len(events),550)
        self.assertFalse(any(e['kind']=='final' for e in events))
        self.assertEqual(len({(e['id'],e['candidate'],e['version']) for e in events}),550)
        self.db.finish('reviewer','passed','all reviewed')
        with self.assertRaises(ValueError):
            self.db.finish('reviewer','passed','retry')
        with self.assertRaises(ValueError):
            self.db.ack('a',2)
        events = self.db.unread('a',1000)
        self.assertEqual([e['id'] for e in events[:6] if e['state']=='passed'],['0','1'])
        self.assertEqual([e['seq'] for e in events if e['kind']=='final'],[551])
        for event in events:
            self.assertEqual(self.db.unread('a',1),[event])
            self.db.db.close()
            self.db = self.open()
            self.assertEqual(self.db.unread('a',1),[event])
            self.db.ack('a',event['seq'])
            self.db.db.close()
            self.db = self.open()
        self.assertEqual(self.db.unread('a'),[])
        self.assertEqual(self.db.unread('b',1000),events)
        cli = [sys.executable,'-B',str(Path(__file__).with_name('task_ledger.py')),str(self.path)]
        self.assertEqual(json.loads(subprocess.check_output(cli+['unread','b']).splitlines()[0]),events[0])
        subprocess.check_call(cli+['ack','b','1'])
        self.assertEqual(self.db.unread('b',1),events[1:2])

    def test_terminal_failure_and_cancel(self):
        for state in ['failed','cancelled']:
            self.db.db.close()
            self.path = self.home/state
            self.db = self.open()
            self.load(1)
            self.db.finish('reviewer',state,'explicit stop')
            with self.assertRaises(ValueError):
                self.db.move('0',0,'worker','start')
            with self.assertRaises(ValueError):
                self.db.finish('reviewer','failed','again')
            self.assertEqual([e['state'] for e in self.db.unread('c')],[state])

    def test_conflict_invalidates_approval(self):
        self.load(2)
        ids = []
        for key in ('0','1'):
            self.db.move(key,0,'worker','start')
            c = self.db.stage(key,1,'worker',self.home,'lib/a',b'base',key.encode())
            ids.append(c)
            self.db.move(key,1,'worker','submit',c,'artifact')
            with self.assertRaises(ValueError):
                self.db.enqueue(key,c,b'base')
            self.db.move(key,2,'reviewer','pass',c,'verified',0,'PASS','log')
        with self.assertRaises(ValueError):
            self.db.enqueue('0',ids[0],b'external')
        self.assertTrue(self.db.enqueue('0',ids[0],b'base'))
        self.assertFalse(self.db.enqueue('0',ids[0],b'base'))
        with self.assertRaises(ValueError):
            self.db.enqueue('1',ids[1],b'base')
        self.db.move('0',3,'reviewer','return',ids[0],'conflict')
        with self.assertRaises(ValueError):
            self.db.enqueue('0',ids[0],b'base')
        self.assertTrue(self.db.enqueue('1',ids[1],b'base'))
        self.assertFalse((self.home/'lib/a').exists())
        self.assertEqual(len({Path(p).parent for p, in self.db.db.execute('SELECT path FROM patches')}),2)

    def test_snapshot_before_replay(self):
        self.load(3)
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            def approve(key):
                db = self.open()
                try:
                    candidate = 'a'*64
                    db.move(key,0,'worker','start')
                    db.move(key,1,'worker','submit',candidate,'artifact')
                    db.move(key,2,'reviewer','pass',candidate,'verified',0,'PASS','log')
                finally:
                    db.db.close()
            list(pool.map(approve,['0','1']))
        self.db.move('2',0,'bg','start')
        snapshot = self.db.sync('cli')
        self.assertEqual(snapshot['active'],{'2':'bg'})
        self.assertEqual(snapshot['counts'],{'passed':2,'running':1})
        self.assertCountEqual([e['id'] for e in snapshot['events'] if e['state']=='passed'],['0','1'])
        for e in snapshot['events']:
            self.db.ack('cli', e['seq'])
        self.db.move('0',3,'reviewer','return','a'*64,'supplement')
        cli = [sys.executable,'-B',str(Path(__file__).with_name('task_ledger.py')),str(self.path)]
        snapshot = json.loads(subprocess.check_output(cli+['sync','cli']))
        self.assertEqual(snapshot['counts']['passed'],1)
        self.assertEqual(snapshot['active'],{'2':'bg'})
        self.assertEqual([e['state'] for e in snapshot['events']],['returned'])

    def test_fifty_nodes(self):
        self.load(50)
        old = self.db
        old.move('0',0,'worker','start')
        old.move('0',1,'worker','submit','bad','failed test')
        old.move('0',2,'reviewer','return','bad','failed dependency')
        old.move('2',0,'dead','start',lease_seconds=1)
        with patch('task_ledger.time.time',return_value=9999999999):
            old.move('2',1,'replacement','start')
        with self.assertRaises(ValueError):
            old.move('2',1,'dead','submit','stale','test')

        def process(n):
            db = self.open()
            try:
                k = str(n)
                worker = 'replacement' if n==2 else 'worker'
                v = 2 if n==2 else 1
                if n!=2:
                    db.move(k,0,worker,'start')
                if n==1:
                    self.assertEqual(db.history('0')[-1][1],'returned')
                    db.move(k,v,worker,'submit','unbuilt','upstream failed')
                    db.move(k,v+1,'reviewer','block','unbuilt','dependency 0')
                    return 'blocked'
                if n%10==0:
                    db.move(k,v,worker,'submit','limited','HTTP 429')
                    db.move(k,v+1,'reviewer','block','limited','quota')
                    db.move(k,v+2,worker,'start')
                    v+=3
                name = 'shared' if n in (3,4) else k
                c=db.stage(k,v,worker,self.home,name,b'',k.encode())
                db.move(k,v,worker,'submit',c,'patch')
                db.move(k,v+1,'reviewer','pass',c,'verified',0,'PASS','ok')
                try:
                    self.assertTrue(db.enqueue(k,c,b''))
                except ValueError as err:
                    self.assertEqual(str(err),'conflicting target')
                    db.move(k,v+2,'reviewer','return',c,'conflict')
                    return 'returned'
                self.assertFalse(db.enqueue(k,c,b''))
                return 'passed'
            finally:
                db.db.close()
        with concurrent.futures.ThreadPoolExecutor(16) as pool:
            results = list(pool.map(process,range(1,50)))
        self.assertEqual(results.count('passed'),47)
        self.assertEqual(old.counts(),{'passed':47,'blocked':1,'returned':2})
        self.assertEqual(old.db.execute('SELECT count(DISTINCT candidate) FROM queue').fetchone(),(47,))
        for key,v,state in old.db.execute('SELECT id,version,state FROM tasks'):
            history=old.history(key)
            self.assertEqual(len(history),v)
            self.assertEqual(history[-1][1],state)
        self.assertEqual(old.db.execute('PRAGMA integrity_check').fetchone(),('ok',))

    @unittest.skipUnless(sys.platform=='linux','Linux process crash injection')
    def test_kill_at_transaction_boundaries(self):
        self.load(12)
        rng = random.Random(4703)
        for i in range(12):
            key = str(i)
            stage = i%4
            stmt = ['INSERT INTO events','INSERT OR IGNORE INTO patches','UPDATE tasks','INSERT OR IGNORE INTO queue'][stage]
            after = rng.choice([False,True])
            script = '''from task_ledger import Ledger
import sys,os,signal
path,key,root,stmt,stage,after=sys.argv[1:]
d=Ledger(path,['reviewer'])
def kill(): os.kill(os.getpid(),signal.SIGKILL)
def hook(sql):
    if sql.startswith(stmt) and (stage!='2' or 'passed' in sql):kill()
c=None
for i in range(4):
    if i==int(stage) and after=='False': d.db.set_trace_callback(hook)
    if i==0:d.move(key,0,'dead','start',lease_seconds=30)
    if i==1:c=d.stage(key,1,'dead',root,key,b'',key.encode())
    if i==2:
        d.move(key,1,'dead','submit',c,'patch')
        d.move(key,2,'reviewer','pass',c,'checked',0,'PASS','log')
    if i==3:d.enqueue(key,c,b'')
    if i==int(stage):kill()
'''
            child = subprocess.run([sys.executable,'-B','-c',script,str(self.path),key,str(self.home),stmt,str(stage),str(after)],cwd=Path(__file__).parent,timeout=10)
            self.assertEqual(child.returncode,-signal.SIGKILL)
            self.db.db.close()
            self.db=self.open()
            state,v,c = self.db.db.execute('SELECT state,version,candidate FROM tasks WHERE id=?',(key,)).fetchone()
            self.assertEqual(v,len(self.db.history(key)))
            if state=='running':
                with self.assertRaises(ValueError):
                    self.db.move(key,v,'new','start')
                with patch('task_ledger.time.time',return_value=9999999999):
                    self.db.move(key,v,'new','start')
                with self.assertRaises(ValueError):
                    self.db.move(key,v,'dead','submit','stale','log')
                v+=1
            if state=='pending':
                self.db.move(key,v,'new','start')
                v+=1
            if state in ('pending','running'):
                c=self.db.stage(key,v,'new',self.home,key,b'',key.encode())
                self.db.move(key,v,'new','submit',c,'log')
                v+=1
            if state!='passed':
                self.db.move(key,v,'reviewer','pass',c,'verified',0,'PASS','log')
            self.db.enqueue(key,c,b'')
        self.assertEqual(self.db.counts(),{'passed':12})
        self.assertEqual(self.db.db.execute('SELECT count(*) FROM queue').fetchone(),(12,))


if __name__=='__main__':
    unittest.main()
