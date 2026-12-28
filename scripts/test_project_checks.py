import hashlib
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest
from project_checks import Check, Registry, verdict


class Checks(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)/'project'
        self.root.mkdir()
        self.logs = self.root.parent/'evidence'

    def test_malformed_never_passes(self):
        for parser, text in [('cargo','test result: ok. 3 passed; 0 failed; 0 ignored;'),
                            ('go','ok  example.org/project 0.504s'),('pytest','13 passed in 0.02s'),
                            ('npm','TAP version 13\n# pass 4\n# fail 0')]:
            self.assertEqual(verdict(parser,0,text),'PASS')
            for bad in [text+'\njunk',text+'\n\ufffd','','OK','PASS','test result: ok.','not ok 2\n'+text,text+'\nFAIL','0 passed in 1s']:
                self.assertNotEqual(verdict(parser,0,bad),'PASS')
            self.assertEqual(verdict(parser,1,text),'FAIL')

    def test_registry_and_artifacts(self):
        args = (sys.executable,'-I','-c','print("1 passed in 0.02s")')
        specs = [Check(k,k,args,'pytest','1.2.3') for k in ['unit','integration','pty']]
        digest = hashlib.sha256(b'good').hexdigest()
        specs.append(Check('asset','artifact',args,'exit','v1','out',digest))
        with self.assertRaises(PermissionError):
            Registry(self.root,[],self.logs,specs)
        with self.assertRaises(ValueError):
            Registry(self.root,[self.root],self.logs,[Check('bad','artifact',args,'pytest','v1','out',digest)])
        registry = Registry(self.root,[self.root],self.logs,specs)
        with self.assertRaises(KeyError):
            registry.run('unlisted','node')
        for k in ['unit','integration','pty']:
            row = registry.run(k,'node')
            self.assertEqual(row['result'],'PASS')
            self.assertEqual(row,json.loads(Path(row['stdout_ref']).with_name('result.json').read_text()))
        self.assertEqual(registry.run('asset','node')['result'],'FAIL')
        for value,expected in [(b'good','PASS'),(b'bad','FAIL')]:
            (self.root/'out').write_bytes(value)
            self.assertEqual(registry.run('asset','node')['result'],expected)

    def test_tails_timeout_and_stderr(self):
        def check(code):
            return Registry(self.root,[self.root],self.logs,[Check('one','unit',(sys.executable,'-I','-c',code),'pytest','v1')])
        record = check("import sys;print('a'*64000);print('1 passed in 1s');print('oops',file=sys.stderr)").run('one','k')
        self.assertEqual(record['exit'],0)
        self.assertEqual(record['result'],'UNKNOWN')
        self.assertEqual(len(record['stdout']),32768)
        self.assertEqual(record['stderr'],'oops\n')
        self.assertEqual(Path(record['stderr_ref']).read_text(),'oops\n')
        self.assertEqual(Path(record['stdout_ref']).read_text(),'a'*64000+'\n1 passed in 1s\n')
        self.assertGreater(record['duration'],0)
        self.assertEqual(check('import time;time.sleep(20)').run('one','k',timeout=.05)['result'],'TIMEOUT')

    def test_targeted_diagnostics(self):
        fmt = shutil.which('gofmt')
        self.assertTrue(fmt)
        registry = Registry(self.root,[self.root],self.logs,[
            Check('format','lint',(fmt,'-w','{file}'),'exit','go'),
            Check('syntax','lint',(fmt,'-e','{file}'),'exit','go'),
            Check('python','lint',(sys.executable,'-I','-c','import sys;compile(open(sys.argv[1]).read(),sys.argv[1],"exec")','{file}'),'exit','py3')])
        rules = {'.go':['format','syntax'],'.py':['python']}
        untouched=self.root/'untouched.go'
        untouched.write_text('package main;')
        (self.root/'target.go').write_text('package main\nfunc f( ){}')
        result=registry.diagnose('t','target.go',rules)
        self.assertEqual([x['result'] for x in result],['OK','OK'])
        self.assertIn('func f() {}',(self.root/'target.go').read_text())
        self.assertEqual(untouched.read_text(),'package main;')
        (self.root/'broken.py').write_text('def (')
        row=registry.diagnose('repair','broken.py',rules)[0]
        self.assertEqual((row['result'],row['node']),('FAIL','repair'))
        self.assertIn('SyntaxError',row['stderr'])
        with self.assertRaises(ValueError):
            registry.diagnose('t','../target.go',rules)
