import json
import subprocess as sp
import sys
import tempfile
import unittest
from pathlib import Path
from task_ledger import Ledger, PAUSED

class Supervisor(unittest.TestCase):
    def setUp(self):
        tmp=tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path=Path(tmp.name)
        src=self.path/'tasks.csv'
        src.write_text('编号\na\nb\nc\nd\ne\nf\ng\n')
        self.db=Ledger(self.path/'db',['boss'])
        self.addCleanup(self.db.db.close)
        self.db.load(src)
        self.cli=[sys.executable,'-B',str(Path(__file__).with_name('task_ledger.py')),str(self.path/'db')]

    def test_resume(self):
        for key,state in zip('abcdef',PAUSED):
            self.db.move(key,0,'agent','start')
            with self.assertRaises(ValueError): self.db.move(key,1,'boss',state)
            self.db.move(key,1,'boss',state,evidence='why '+state)
        self.db.move('g',0,'agent','start')
        self.db.move('g',1,'agent','submit','c','report')
        self.db.move('g',2,'boss','return','c','why returned')
        result=json.loads(sp.check_output(self.cli+['/goal']))
        self.assertEqual(result,json.loads(sp.check_output(self.cli+['/tasks'])))
        self.assertEqual(len(set(t['next'] for t in result['tasks'])),7)
        other=Ledger(self.path/'other',[])
        other.db.close()
        for row in result['tasks']:
            self.assertEqual(row['evidence'],'why '+row['state'])
            args=[row['id'],str(row['version'])]
            cmd=self.cli+['task','resume']
            for run,ok in [(other.run_id,False),(result['run'],True),(result['run'],False)]:
                self.assertEqual(sp.run(cmd+[run]+args,capture_output=True).returncode==0,ok)
        self.assertEqual(len(self.db.sync('a')['active']),7)
        self.assertNotEqual(sp.run(self.cli[:-1]+[str(self.path/'absent'),'/goal'],capture_output=True).returncode,0)
        self.assertFalse((self.path/'absent').exists())

    def test_workers(self):
        jobs={}
        for i,k in enumerate('abcde'):
            self.db.move(k,0,k,'start')
            jobs[k]=sp.Popen([sys.executable,'-I','-c',f'import sys;print("job-{k}");sys.exit({i})'],stdout=sp.PIPE)
        for k,state in zip(jobs,['partial','waiting_quota','failed','cancelled','budget_stop']):
            p=jobs[k]; out=p.communicate(timeout=10)[0]
            self.assertEqual(out.decode().strip(),'job-'+k)
            self.assertEqual(p.returncode,'abcde'.index(k))
            self.db.move(k,1,'boss',state,evidence='429' if k=='b' else str(p.returncode))
            with self.assertRaises(ValueError):self.db.move(k,1,'boss',state,evidence='late')
        snapshot=self.db.sync('cli')
        self.assertFalse(snapshot['active'])
        self.assertEqual([e['id'] for e in snapshot['events'] if e['version']==2],list('abcde'))
        for e in snapshot['events']:self.db.ack('cli',e['seq'])
        self.assertFalse(self.db.unread('cli'))
        self.db.resume(self.db.run_id,'b',2,'replacement')
        self.assertEqual(self.db.sync('cli')['active'],{'b':'replacement'})
        self.db.finish('boss','failed','stop')
        self.assertFalse(self.db.sync('cli')['active'])
        self.assertNotIn('running',self.db.counts())

    def test_empty(self):
        for k in 'ab':
            self.db.move(k,0,k,'start');self.db.move(k,1,k,'submit','x','candidate')
            for report,log,code in [('','log',0),('PASS','',0),('PASS','log',1)]:
                (self.path/'report').write_text(report);(self.path/'log').write_text(log)
                with self.assertRaises(ValueError):self.db.review_files(k,2,'boss','x',self.path/'report',self.path/'log',code)
                self.assertEqual(self.db.history(k)[-1][1],'review')
            self.db.move(k,2,'boss','return','x','missing evidence')
        self.assertEqual(self.db.counts()['returned'],2)
