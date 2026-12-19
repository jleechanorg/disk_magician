use std::process::Command;

const DISKM: &str = env!("CARGO_BIN_EXE_diskm");

#[test]
fn packaged_binary_reports_missing_lease_as_unknown() {
    let root = std::env::temp_dir().join(format!("diskm-growth-missing-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let result = Command::new(DISKM)
        .args(["growth", "--run"])
        .arg(root.join("missing"))
        .arg("--output")
        .arg(&root)
        .arg("--pack")
        .arg(&root)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(result.status.code(), Some(75));
    assert!(result.stderr.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["gap"], "run");
    assert!(report["placement"].is_null());
    assert!(report["allocated_bytes"].is_null());
}

#[test]
fn documented_growth_supervisor_pairs_bounded_cli_samples_and_finishes_once() {
    let script = r#"
import pathlib, re, stat, tempfile
root = pathlib.Path.cwd()
playbook = (root / 'docs/operator-playbook.md').read_text()
section = playbook.split('### Optional worker growth pilot', 1)[1]
match = re.search(r'```python\n(.*?)\n```', section, re.S)
assert match, 'documented pilot Python example missing'
namespace = {}
exec(compile(match.group(1), 'docs/operator-playbook.md', 'exec'), namespace)
run, sample_growth = namespace['run_growth_pilot'], namespace['sample_growth']
def sample(place, size=10, gap=None, run_id=99, pack_id=10):
    return {'v':1,'run':[7,run_id],'placement':place,'pack':[8,pack_id],
            'temp_files':1,'allocated_bytes':size,'gap':gap}

with tempfile.TemporaryDirectory(prefix='diskm-growth-pilot-test-') as td:
    fake = pathlib.Path(td) / 'diskm'
    fake.write_text('''#!/usr/bin/env python3
import json,sys,time
out=sys.argv[sys.argv.index("--output")+1]
if out == "slow": time.sleep(2)
if out == "malformed": print("not-json")
else:
 size = 10 if out == "first" else 24
 place = "in_run" if out == "first" else "outside_run"
 print(json.dumps({"v":1,"run":[7,99],"placement":place,"pack":[8,10],"temp_files":1,"allocated_bytes":size,"gap":None}))
''')
    fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
    before = sample_growth(str(fake), '/run','first','/pack', 0.2)
    after = sample_growth(str(fake), '/run','second','/pack', 0.2)
    assert before['allocated_bytes'] == 10 and after['allocated_bytes'] == 24
    assert sample_growth(str(fake), '/run','slow','/pack', 0.05) is None
    assert sample_growth(str(fake), '/run','malformed','/pack', 0.2) is None

    finished, emitted, calls = [], [], []
    rc = run(str(fake),'/run','first',lambda:'second','/pack',
             lambda:(calls.append('worker') or 23), finished.append,
             emitted.append, sample_timeout=0.2)
    assert rc == 23 and calls == ['worker'] and finished == [23]
    assert emitted == [{'placement_before':'in_run','placement_after':'outside_run',
                        'shared_temp_delta_bytes':14}]

# Sampling failures never affect worker result or exactly-once finish.
for bad in [TimeoutError('mock timeout'), {'v':True},
            {'v':1,'run':[7,99],'placement':'in_run','pack':[8,10],
             'temp_files':True,'allocated_bytes':10,'gap':None}]:
    emitted, finished = [], []
    def sampler(*args):
        if isinstance(bad, Exception): raise bad
        return bad
    namespace['sample_growth'] = sampler
    rc = run('mock','/run','/run',lambda:'/run','/pack',
                                lambda:17,finished.append,emitted.append, 5)
    namespace['sample_growth'] = sample_growth
    assert rc == 17 and finished == [17]
    assert emitted == [{'placement_before':None,'placement_after':None,
                        'shared_temp_delta_bytes':None}]

# Signed deltas and gaps/mismatched identities remain explicit.
for pair, expected in [
    ([sample('in_run',20), sample('in_run',10)], -10),
    ([sample('in_run',10), sample('in_run',10)], 0),
    ([sample('in_run',10), sample('in_run',20,gap='pack')], None),
    ([sample('in_run',10), dict(sample('in_run',20), run=[7,100])], None),
    ([sample('in_run',10), dict(sample('in_run',20), pack=[8,11])], None),
]:
    values = iter(pair)
    namespace['sample_growth'] = lambda *args: next(values)
    emitted, finished = [], []
    run('mock','/run','/run',lambda:'/run','/pack',lambda:0,
        finished.append,emitted.append, 5)
    assert emitted[0]['shared_temp_delta_bytes'] == expected
    assert finished == [0]
partial = dict(sample("in_run", 0), gap="pack", allocated_bytes=None, temp_files=None, pack=None)
namespace["sample_growth"] = lambda *args: partial
emitted, finished = [], []
assert run("mock", "/run", "/run", lambda: "/run", "/pack", lambda: 0,
           finished.append, emitted.append, 5) == 0
assert finished == [0] and emitted == [dict(placement_before="in_run", placement_after="in_run",
                                          shared_temp_delta_bytes=None)]
namespace['sample_growth'] = sample_growth

finished=[]
try:
    run('mock','/run','/run',lambda:'/run','/pack',
        lambda:(_ for _ in ()).throw(ValueError('worker')), finished.append, lambda _:None, 5)
except ValueError as error:
    assert str(error) == 'worker'
else:
    raise AssertionError('worker exception was swallowed')
assert finished == [1]
"#;
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("Cargo manifest lives under rust/");
    let result = Command::new("python3")
        .arg("-c")
        .arg(script)
        .current_dir(repo)
        .output()
        .expect("python3 is required by repository tests");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
