"""Local review ledger. Only the supervisor owns this DB and binds actor identities.

python3 scripts/task_ledger.py DATABASE [original.csv]
python3 scripts/task_ledger.py DATABASE /goal  # or /tasks
python3 scripts/task_ledger.py DATABASE task resume RUN_ID TASK_ID VERSION
python3 scripts/task_ledger.py DATABASE /dashboard
python3 scripts/task_ledger.py DATABASE sync CLIENT
python3 scripts/task_ledger.py DATABASE ack CLIENT SEQ

Read sync first, process in order and acknowledge only after handling each event.
Use a new database per run. A final verdict seals it against further changes.
Workers submit results to the supervisor; never give workers DB write access.
"""
import math
import os
import uuid
import time
import tempfile
import hashlib
import csv
import json
import sqlite3
import sys
from pathlib import Path


PAUSED = {'waiting_task':'等待依赖完成后恢复', 'waiting_quota':'额度恢复后重试',
          'budget_stop':'确认新预算后重派', 'cancelled':'仅人工确认后重派',
          'failed':'检查错误后重派', 'partial':'核对已有产物后续做'}
NEXT = dict(PAUSED, pending='领取任务', running='等待执行结果', review='独立复核',
            blocked='排除阻塞后重派', returned='依据退回意见修正', passed='查看证据')


class Ledger:
    def __init__(self, path, reviewers):
        self.reviewers = frozenset(reviewers)
        self.db = sqlite3.connect(path, timeout=15, isolation_level='IMMEDIATE')
        self.db.execute('PRAGMA foreign_keys=ON')
        self.db.executescript('''
            CREATE TABLE IF NOT EXISTS run_identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                run_id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS tasks(
                id TEXT PRIMARY KEY, source TEXT NOT NULL, state TEXT DEFAULT 'pending',
                version INTEGER DEFAULT 0, worker TEXT, candidate TEXT);
            CREATE TABLE IF NOT EXISTS links(
                src TEXT REFERENCES tasks, kind TEXT CHECK(kind IN ('parent','duplicate')),
                dst TEXT REFERENCES tasks, CHECK(src<>dst), PRIMARY KEY(src,kind,dst));
            CREATE TABLE IF NOT EXISTS events(
                seq INTEGER PRIMARY KEY, id TEXT REFERENCES tasks, version INTEGER,
                state TEXT, actor TEXT, candidate TEXT, evidence TEXT, UNIQUE(id,version));
            CREATE TABLE IF NOT EXISTS model_health(
                name TEXT PRIMARY KEY, status TEXT, observed REAL NOT NULL);
            CREATE TABLE IF NOT EXISTS settings(name TEXT PRIMARY KEY, enabled INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS cursors(client TEXT PRIMARY KEY, seq INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS final(singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                seq INTEGER, state TEXT, actor TEXT, reason TEXT);
            CREATE TABLE IF NOT EXISTS leases(id TEXT PRIMARY KEY REFERENCES tasks, expires INTEGER);
            CREATE TABLE IF NOT EXISTS patches(candidate TEXT PRIMARY KEY,id TEXT REFERENCES tasks,
                version INTEGER,name TEXT,base TEXT,digest TEXT,path TEXT);
            CREATE TABLE IF NOT EXISTS queue(name TEXT PRIMARY KEY,candidate TEXT UNIQUE REFERENCES patches);
        ''')

        with self.db:
            self.db.execute('INSERT OR IGNORE INTO run_identity VALUES(1,?)',(uuid.uuid4().hex,))
            self.run_id = self.db.execute('SELECT run_id FROM run_identity').fetchone()[0]

    def load(self, path, links=()):
        with self.db, Path(path).open(encoding='utf-8-sig', newline='') as f:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            for row in csv.DictReader(f):
                key = row['编号'].strip()
                if not key or None in row or None in row.values():
                    raise ValueError('invalid task')
                raw = json.dumps(row, sort_keys=True, ensure_ascii=False)
                self.db.execute('INSERT INTO tasks(id,source) VALUES(?,?) ON CONFLICT(id) DO NOTHING', (key, raw))
                if self.db.execute('SELECT source FROM tasks WHERE id=?', (key,)).fetchone() != (raw,):
                    raise ValueError('conflicting source: ' + key)
            self.db.executemany('INSERT INTO links VALUES(?,?,?) ON CONFLICT DO NOTHING', links)

    def _open_run(self):
        if self.db.execute('SELECT 1 FROM final').fetchone():
            raise ValueError('run already finalized')

    def finish(self, actor, outcome, reason):
        if actor not in self.reviewers or outcome not in ('passed', 'failed', 'cancelled') or not reason.strip():
            raise ValueError('explicit supervisor verdict required')
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            counts = self.counts()
            if not counts or (outcome == 'passed' and set(counts) != {'passed'}):
                raise ValueError('outstanding tasks')
            if outcome != 'passed':
                for key, version in self.db.execute("SELECT id,version FROM tasks WHERE state='running'").fetchall():
                    self.db.execute('INSERT INTO events(id,version,state,actor,candidate,evidence) VALUES(?,?,?,?,?,?)',
                                    (key,version+1,outcome,actor,'',json.dumps(dict(evidence=reason))))
                    self.db.execute('UPDATE tasks SET state=?, version=version+1 WHERE id=?',(outcome,key))
                self.db.execute('DELETE FROM leases')
            seq = self.db.execute('SELECT coalesce(max(seq),0)+1 FROM events').fetchone()[0]
            self.db.execute('INSERT INTO final VALUES(1,?,?,?,?)', (seq, outcome, actor, reason))

    def unread(self, client, limit=100):
        if not client.strip() or not 1 <= limit <= 1000:
            raise ValueError('invalid subscriber or page size')
        rows = self.db.execute('''
            WITH stream AS (
                SELECT seq,id,version,state,candidate,evidence,'task' FROM events
                UNION ALL SELECT seq,NULL,NULL,state,NULL,reason,'final' FROM final
            ) SELECT * FROM stream WHERE seq > coalesce(
                (SELECT seq FROM cursors WHERE client=?),0) ORDER BY seq LIMIT ?''', (client,limit))
        return [dict(seq=s, id=i, version=v, state=st, candidate=c, kind=k,
                     source='supervisor', next=NEXT.get(st,'查看运行结论'),
                     reason=e if k == 'final' else json.loads(e)['evidence'])
                for s,i,v,st,c,e,k in rows]

    def sync(self, client):
        """Take task counts, active workers and the next unread page at one snapshot."""
        with self.db:
            self.db.execute('BEGIN')
            active = dict(self.db.execute("SELECT id,worker FROM tasks JOIN leases USING(id) WHERE state='running' AND expires>? ORDER BY id",(int(time.time()),)))
            counts = self.counts()
            events = self.unread(client)
            return dict(counts=counts, active=active, events=events)

    def ack(self, client, seq):
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            first = self.unread(client, 1)
            if not first or first[0]['seq'] != seq:
                raise ValueError('stale or out-of-order acknowledgement')
            self.db.execute('INSERT INTO cursors VALUES(?,?) ON CONFLICT(client) DO UPDATE SET seq=excluded.seq',
                            (client, seq))

    def stage(self, key, version, worker, root, relative, base, content):
        """Supervisor-owned immutable patch storage; never writes a checkout."""
        path = Path(relative)
        if path.is_absolute() or '..' in path.parts or not path.name or '.git' in path.parts:
            raise ValueError('invalid patch path')
        name = path.as_posix()
        before = hashlib.sha256(base).hexdigest()
        digest = hashlib.sha256(content).hexdigest()
        candidate = hashlib.sha256(json.dumps([key,version,name,before,digest]).encode()).hexdigest()
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            if not self.db.execute("SELECT 1 FROM tasks WHERE id=? AND version=? AND worker=? AND state='running'",
                                   (key,version,worker)).fetchone():
                raise ValueError('stale worker')
            if self.db.execute('SELECT 1 FROM leases WHERE id=? AND expires<=?',(key,int(time.time()))).fetchone():
                raise ValueError('expired worker')
            directory = Path(root).resolve()/hashlib.sha256(key.encode()).hexdigest()
            directory.mkdir(mode=0o700, parents=True, exist_ok=True)
            if directory.is_symlink():
                raise ValueError('unsafe staging directory')
            target = directory/candidate
            if not target.exists():
                with tempfile.NamedTemporaryFile(dir=directory,delete=False) as f:
                    f.write(content)
                    f.flush()
                    os.fsync(f.fileno())
                os.replace(f.name,target)
            if target.is_symlink() or target.read_bytes()!=content:
                raise ValueError('corrupt staging file')
            self.db.execute('INSERT OR IGNORE INTO patches VALUES(?,?,?,?,?,?,?)',
                            (candidate,key,version,name,before,digest,str(target)))
        return candidate

    def enqueue(self, key, candidate, current):
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            row = self.db.execute('''SELECT p.name,p.base,p.digest,p.path FROM patches p
                JOIN tasks t ON t.id=p.id AND t.candidate=p.candidate AND t.version=p.version+2
                WHERE t.id=? AND p.candidate=? AND t.state='passed' ''', (key,candidate)).fetchone()
            if not row:
                raise ValueError('candidate not approved')
            name, base, digest, path = row
            if (hashlib.sha256(current).hexdigest()!=base or Path(path).is_symlink() or
                    hashlib.sha256(Path(path).read_bytes()).hexdigest()!=digest):
                raise ValueError('stale base or changed candidate')
            previous = self.db.execute('SELECT candidate FROM queue WHERE name=?',(name,)).fetchone()
            if previous and previous != (candidate,):
                raise ValueError('conflicting target')
            self.db.execute('INSERT OR IGNORE INTO queue VALUES(?,?)',(name,candidate))
            return not previous

    def observe_model(self, actor, name, status):
        """Supervisor supplies a local alias, never an endpoint, key or raw exception."""
        if (actor not in self.reviewers or not isinstance(name, str) or not 1 <= len(name) <= 80
                or not name.isascii() or not all(c.isalnum() or c in '._-' for c in name)
                or status not in ('healthy', 'degraded', 'quota', 'unavailable')):
            raise ValueError('invalid supervisor observation')
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            self.db.execute('INSERT OR REPLACE INTO model_health VALUES(?,?,?)', (name,status,time.time()))

    def authorize_email(self, actor, enabled):
        """Run-scoped opt-in flag only: the dashboard never contacts a mail server."""
        if actor not in self.reviewers or type(enabled) is not bool:
            raise ValueError('explicit reviewer consent required')
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            self.db.execute("INSERT OR REPLACE INTO settings VALUES('email',?)", (enabled,))

    def dashboard(self):
        """One read transaction. Count unexpired leases, not stale running rows."""
        with self.db:
            self.db.execute('BEGIN')
            counts = dict.fromkeys(NEXT, 0)
            counts.update(self.counts())
            now = time.time()
            active = self.db.execute("SELECT count(*) FROM leases JOIN tasks USING(id) "
                "WHERE state='running' AND expires>?", (now,)).fetchone()[0]
            health = {name: status if 0 <= now-at < 300 else 'unknown'
                      for name,status,at in self.db.execute('SELECT * FROM model_health ORDER BY name')}
            mail = self.db.execute("SELECT enabled FROM settings WHERE name='email'").fetchone() == (1,)
            # Only current independent approvals count, never a submission, a returned
            # candidate, or a historical review without a timestamp.
            times = sorted(t for (t,) in self.db.execute(
                "SELECT json_extract(e.evidence,'$.passed_at') FROM events e "
                "JOIN tasks t USING(id,version) WHERE t.state='passed' ORDER BY e.seq DESC LIMIT 32")
                if isinstance(t, (int, float)) and 0 < t <= now)
            remaining = sum(counts.values()) - counts['passed']
            eta = 'unknown' if remaining or not counts['passed'] else 0
            if (remaining and len(times) >= 3 and times[-1] > times[0]
                    and now-times[-1] <= max(60, times[-1]-times[0])
                    and not counts['blocked'] and not counts['waiting_quota']
                    and not any(counts[x] for x in PAUSED) and active == counts['running']):
                eta = math.ceil(remaining * (times[-1]-times[0]) / (len(times)-1))
            return dict(run=self.run_id, counts=counts, concurrency=active,
                        expired=counts['running']-active, eta_seconds=eta, models=health,
                        email_enabled=mail)

    def overview(self):
        """Supervisor UI: show latest evidence, not an inference from process exit."""
        with self.db:
            self.db.execute('BEGIN')
            rows = self.db.execute('''SELECT t.id,t.state,t.version,t.worker,e.evidence,t.candidate
                FROM tasks t LEFT JOIN events e ON t.id=e.id AND t.version=e.version ORDER BY t.id''')
            return [dict(id=k,state=s,version=v,worker=w,evidence=json.loads(e)['evidence'] if e else '',
                         candidate=c,next=NEXT[s]) for k,s,v,w,e,c in rows]

    def resume(self, run, key, version, actor):
        if self.run_id != run:
            raise ValueError('wrong run: query /goal before resuming')
        return self.move(key, version, actor, 'start')

    def counts(self):
        return dict(self.db.execute('SELECT state,count(*) FROM tasks GROUP BY state'))

    def history(self, key):
        return list(self.db.execute('SELECT version,state,actor,candidate,evidence FROM events WHERE id=? ORDER BY version', (key,)))

    def review_files(self, key, version, actor, candidate, report_path, log_path, exit_code):
        """Trusted supervisor supplies artifact paths, not worker-controlled file names."""
        report = Path(report_path).read_bytes()
        log = Path(log_path).read_bytes()
        verdict = report.decode('utf-8').strip()
        if not verdict or not log.strip():
            raise ValueError('missing review artifacts')
        action = {'PASS':'pass','RETURN':'return'}.get(verdict, 'block')
        return self.move(key, version, actor, action, candidate,
                         hashlib.sha256(report).hexdigest(), exit_code, verdict,
                         hashlib.sha256(log).hexdigest())

    def move(self, key, version, actor, action, candidate='', evidence='', exit_code=None,
             outcome='', log='', lease_seconds=3600):
        if not actor.strip():
            raise ValueError('missing authenticated actor')
        with self.db:
            self.db.execute('BEGIN IMMEDIATE')
            self._open_run()
            row = self.db.execute('SELECT state,worker,candidate FROM tasks WHERE id=? AND version=?', (key,version)).fetchone()
            if not row:
                raise ValueError('unknown task or stale version')
            state, worker, old = row
            now = int(time.time())
            lease = self.db.execute('SELECT expires FROM leases WHERE id=?',(key,)).fetchone()
            expired = state == 'running' and lease and lease[0] <= now
            if action == 'start' and (state in ('pending','returned','blocked') or state in PAUSED or expired) and actor not in self.reviewers:
                if type(lease_seconds) is not int or lease_seconds <= 0:
                    raise ValueError('invalid lease')
                self.db.execute('INSERT OR REPLACE INTO leases VALUES(?,?)',(key,now+lease_seconds))
                worker, candidate, dest = actor, '', 'running'
            elif (action in PAUSED and state == 'running' and actor in self.reviewers and
                  actor != worker and evidence.strip()):
                dest, candidate = action, old
            elif action == 'submit' and state == 'running' and actor == worker and not expired:
                if not candidate.strip() or not evidence.strip():
                    raise ValueError('candidate and evidence required')
                dest = 'review'
            elif (state == 'passed' and action == 'return' and actor in self.reviewers and
                  actor != worker and candidate == old and evidence.strip()):
                self.db.execute('DELETE FROM queue WHERE candidate=? AND candidate IN (SELECT candidate FROM patches WHERE id=?)',(candidate,key))
                dest = 'returned'
            elif (state == 'review' and action in ('pass','return','block') and
                  actor in self.reviewers and actor != worker and candidate == old and evidence.strip()):
                dest = {'pass':'passed','return':'returned','block':'blocked'}[action]
                if action == 'pass' and (type(exit_code) is not int or exit_code != 0 or
                                         outcome != 'PASS' or not log.strip()):
                    raise ValueError('no verified PASS')
            else:
                raise ValueError('unauthorized transition')
            if dest != 'running':
                self.db.execute('DELETE FROM leases WHERE id=?',(key,))
            details = dict(evidence=evidence, exit=exit_code, outcome=outcome, log=log)
            if dest == 'passed':
                details['passed_at'] = time.time()
            detail = json.dumps(details, ensure_ascii=False)
            self.db.execute('INSERT INTO events(id,version,state,actor,candidate,evidence) VALUES(?,?,?,?,?,?)',
                            (key,version+1,dest,actor,candidate,detail))
            self.db.execute('UPDATE tasks SET state=?,worker=?,candidate=?,version=version+1 WHERE id=?',
                            (dest,worker,candidate,key))
            return dest


if __name__ == '__main__':
    args = sys.argv[2:]
    importing = len(args)==1 and Path(args[0]).is_file() and args[0] not in ('/tasks','/goal','/dashboard')
    if len(sys.argv)<2 or not (importing or (Path(sys.argv[1]).is_file() and (
            not args or args in (['/goal'],['/tasks'],['/dashboard']) or
            (len(args)==2 and args[0] in ('sync','unread')) or
            (len(args)==3 and args[0]=='ack') or (len(args)==5 and args[:2]==['task','resume'])))):
        sys.exit('expected existing DATABASE and command, or DATABASE original.csv')
    ledger = Ledger(sys.argv[1], ())
    if args == ['/dashboard']:
        print(json.dumps(ledger.dashboard(),ensure_ascii=False))
        sys.exit(0)
    if len(sys.argv) == 3 and sys.argv[2] in ('/goal','/tasks'):
        print(json.dumps(dict(run=ledger.run_id, tasks=ledger.overview()),ensure_ascii=False))
        sys.exit(0)
    if sys.argv[2:4] == ['task','resume']:
        if len(sys.argv) != 7:
            sys.exit('task resume RUN_ID TASK_ID VERSION; query /goal first')
        print(ledger.resume(sys.argv[4],sys.argv[5],int(sys.argv[6]),'manual'))
        sys.exit(0)
    if len(sys.argv) == 3:
        ledger.load(sys.argv[2])
    if len(sys.argv) == 4 and sys.argv[2] == 'sync':
        print(json.dumps(ledger.sync(sys.argv[3]), ensure_ascii=False))
    elif len(sys.argv) == 4 and sys.argv[2] == 'unread':
        for event in ledger.unread(sys.argv[3]):
            print(json.dumps(event,ensure_ascii=False))
    elif len(sys.argv) == 5 and sys.argv[2] == 'ack':
        ledger.ack(sys.argv[3],int(sys.argv[4]))
    else:
        print(json.dumps(ledger.counts()))
