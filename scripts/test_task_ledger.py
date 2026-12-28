import concurrent.futures
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path
from task_ledger import Ledger


class TestLedger(unittest.TestCase):
    def setUp(self):
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.path = Path(home.name)/'ledger.db'
        self.csv = self.path.with_suffix('.csv')
        self.csv.write_text('编号,任务\ntask-119,first\nb,parent\nc,alias\n')
        self.ledger = Ledger(self.path, ['reviewer'])
        self.addCleanup(self.ledger.db.close)
        self.links = [('task-119','parent','b'),('c','duplicate','task-119')]
        self.ledger.load(self.csv,self.links)

    def test_import_reopen_return_evidence(self):
        move = self.ledger.move
        move('task-119',0,'worker','start')
        move('task-119',1,'worker','submit','build1','test1')
        move('task-119',2,'reviewer','return','build1','wrong output',0,'RETURN','log1')
        move('task-119',3,'worker','start')
        move('task-119',4,'worker','submit','build2','test2')
        move('task-119',5,'reviewer','pass','build2','verified',0,'PASS','log2')
        db = Ledger(self.path, [])
        self.addCleanup(db.db.close)
        db.load(self.csv,self.links)
        self.assertEqual(db.counts(),{'passed':1,'pending':2})
        self.assertCountEqual(db.db.execute('SELECT * FROM links'),self.links)
        self.assertEqual([r[1] for r in db.history('task-119')],['running','review','returned','running','review','passed'])
        self.assertIn('wrong output',db.history('task-119')[2][-1])
        self.assertEqual(db.history('task-119')[2][3],'build1')
        self.csv.write_text('编号,任务\nd,new\nb,changed\n')
        with self.assertRaises(ValueError):
            db.load(self.csv)
        self.assertEqual(db.counts(),{'passed':1,'pending':2})

    def test_reject_illegal_or_unproven(self):
        move = self.ledger.move
        with self.assertRaises(ValueError):
            move('b',0,'reviewer','pass','a','ok',0,'PASS','log')
        move('b',0,'w','start')
        with self.assertRaises(ValueError):
            move('b',1,'w','submit','a',' ')
        move('b',1,'w','submit','a','test')
        for actor,cand in [('w','a'),('other','a'),('reviewer','stale')]:
            with self.assertRaises(ValueError):
                move('b',2,actor,'pass',cand,'ok',0,'PASS','log')
        for outcome,code,log in [('RETURN',0,'log'),('PASS',1,'log'),('PASS',0,''),('timeout',0,'log'),('cancelled',0,'log'),('partial',0,'log'),('',0,'log')]:
            with self.assertRaises(ValueError):
                move('b',2,'reviewer','pass','a','ok',code,outcome,log)
        move('b',2,'reviewer','block','a','platform missing')
        self.assertEqual(len(self.ledger.history('b')),3)
        self.assertEqual(self.ledger.counts()['blocked'],1)

    def test_task119_zero_exit_return(self):
        key = 'task-119'
        self.ledger.move(key,0,'w','start')
        self.ledger.move(key,1,'w','submit','v1','artifact')
        report = self.path.with_suffix('.report')
        log = self.path.with_suffix('.log')
        def review():
            return self.ledger.review_files(key,2,'reviewer','v1',report,log,0)
        report.write_text('PASS')
        with self.assertRaises(FileNotFoundError):
            review()
        for r,l in [('PASS',' '),('','log')]:
            report.write_text(r)
            log.write_text(l)
            with self.assertRaises(ValueError):
                review()
        report.write_text('RETURN\n')
        self.assertEqual(review(),'returned')
        self.assertEqual(self.ledger.counts(),{'pending':2,'returned':1})

    def test_dashboard_snapshot_and_consent(self):
        l = self.ledger
        self.assertFalse(l.dashboard()['email_enabled'])
        self.assertEqual(l.dashboard()['eta_seconds'], 'unknown')
        for actor,enabled in [('worker',True),('reviewer',1),('reviewer','yes')]:
            with self.assertRaises(ValueError):
                l.authorize_email(actor,enabled)
        l.authorize_email('reviewer',True)
        l.observe_model('reviewer','local-model','degraded')
        with self.assertRaises(ValueError):
            l.observe_model('worker','local-model','healthy')
        with self.assertRaises(ValueError):
            l.observe_model('reviewer','https://invalid','quota')
        for key in ('b','c','task-119'):
            l.move(key,0,'worker','start')
        l.move('b',1,'worker','submit','a','test')
        l.move('c',1,'reviewer','waiting_quota',evidence='later')
        peer = Ledger(self.path, [])
        self.addCleanup(peer.db.close)
        view = peer.dashboard()
        self.assertEqual([view['counts'][x] for x in ('pending','running','review','returned','blocked','waiting_quota')],[0,1,1,0,0,1])
        self.assertEqual(view['concurrency'],1)
        self.assertTrue(view['email_enabled'])
        self.assertEqual(view['models'],{'local-model':'degraded'})
        l.authorize_email('reviewer',False)
        l.move('b',2,'reviewer','return','a','retry')
        l.move('c',2,'worker','start')
        l.move('c',3,'worker','submit','b','report')
        l.move('c',4,'reviewer','block','b','blocked')
        with patch('task_ledger.time.time',return_value=2**40):
            view = peer.dashboard()
            self.assertEqual(view['models'],{'local-model':'unknown'})
            self.assertEqual((view['expired'],view['concurrency']),(1,0))
            self.assertEqual((view['counts']['returned'],view['counts']['blocked']),(1,1))
            self.assertFalse(view['email_enabled'])

    def test_dashboard_eta_excludes_returned_work(self):
        self.csv.write_text('编号,任务\nd,last\n')
        l = self.ledger
        l.load(self.csv)
        for n,key in enumerate(('b','c','task-119')):
            with patch('task_ledger.time.time',return_value=100+n*10):
                l.move(key,0,'worker','start')
                l.move(key,1,'worker','submit','a','test')
                l.move(key,2,'reviewer','pass','a','independent',0,'PASS','trace')
                self.assertEqual(l.dashboard()['eta_seconds'],10 if n==2 else 'unknown')
        self.assertEqual(l.dashboard()['eta_seconds'],'unknown')
        with patch('task_ledger.time.time',return_value=130):
            l.move('b',3,'reviewer','return','a','regression')
            self.assertEqual(l.dashboard()['eta_seconds'],'unknown')

    def test_racing_claims(self):
        def claim(i):
            db = Ledger(self.path,['reviewer'])
            try:
                return db.move('c',0,str(i),'start')
            except ValueError:
                return 'stale'
            finally:
                db.db.close()
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            self.assertEqual(list(pool.map(claim,range(50))).count('running'),1)
        self.assertEqual(len(self.ledger.history('c')),1)


if __name__ == '__main__':
    unittest.main()
