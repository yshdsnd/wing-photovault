// Run with Node.js 20+ and explicit paths to the preserved CLI and new binary directory.
// Only the generated fixture is writable. Keep the directory for comparison after failures.
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { deepStrictEqual, equal, ok } from 'node:assert/strict';

if (![4, 5].includes(process.argv.length)) throw Error('node tools/e1-compare.mjs V10_CLI V11_BIN_DIRECTORY [MIGRATE_BIN_DIRECTORY]');
const root = mkdtempSync(join(tmpdir(), 'wingpv-e1-'));
console.log('Synthetic fixture:', root);
const [, , oldCli, productDir, migrationDir = productDir] = process.argv;
const binary = name => resolve(name === 'wingpv' ? productDir : migrationDir, name + (process.platform === 'win32' ? '.exe' : ''));
const db = [join(root, 'old.db'), join(root, 'new.db')];
const cli = [resolve(oldCli), binary('wingpv')];
const folders = ['old', 'new'].map(name => join(root, name));
const configs = folders.map((dir, side) => {
    mkdirSync(dir);
    const path = join(dir, 'test.toml');
    let body = '[host]\nid="e1"\nname="E1"\n[general]\ndb_path=' + JSON.stringify(db[side]) +
        '\n[exif]\nbackend="native"\n';
    for (const [id, tier, media] of [['hot1','hot','ssd'], ['warm1','warm','ssd'], ['bak','backup','nas']]) {
        const folder = join(dir, id);
        mkdirSync(folder);
        body += '\n[[storages]]\nid="' + id + '"\nroot=' + JSON.stringify(folder) +
            '\ntier="' + tier + '"\nmedia="' + media + '"\nfailure_domain="' + id +
            '"\nbackup_mode="' + (tier === 'backup' ? 'managed' : 'none') + '"\n';
        if (tier === 'hot') for (let i = 0; i < 13; i++)
            writeFileSync(join(folder, 'a' + i + '.jpg'), 'synthetic' + i);
    }
    mkdirSync(join(dir, 'card'));
    writeFileSync(join(dir, 'card', 'photo.jpg'), 'import fixture');
    writeFileSync(path, body);
    return path;
});

function run(exe, args, exit = 0) {
    const result = spawnSync(exe, args, { cwd: root, encoding: 'utf8', timeout: 120000 });
    if (result.error) throw result.error;
    equal(result.status, exit, args.join(' ') + '\n' + result.stderr);
    return result;
}
function command(side, args, format = 'json', exit = 0) {
    const {stdout, stderr} = run(cli[side], ['--config', configs[side], '--format', format, ...args], exit);
    if (exit) ok(stderr.length);
    return format === 'json' ? JSON.parse(stdout) : stdout.trim().split(/\r?\n/).filter(Boolean).map(JSON.parse);
}
function both(args, format, exit) {
    const result = [0,1].map(i => command(i, typeof args === 'function' ? args(i) : args, format, exit));
    const first = Array.isArray(args) ? args : args(0);
    console.log(first.slice(0,2).join(' '), exit || 0);
    return result;
}

// Seed exactly once so file IDs and public IDs are independent of scan scheduling.
command(0, ['db','init']);
command(0, ['scan']);
// Exercise a relative output directory, including the Windows free-space check.
run(binary('wingpv-migrate'), [db[0], './new.db', '-n']);
ok(!existsSync(db[1]));
run(binary('wingpv-migrate'), db);
for (const step of ['prepare','switch','check','resume']) {
    run(binary('wingpv-cutover'), [step, db[0], ...(step === 'prepare' ? [db[1]] : [])]);
    if (step === 'switch') {
        equal(command(1, ['db','status']).schema_version, 11);
        const rejected = run(cli[1], ['--config',configs[1],'db','init'], 1);
        ok(rejected.stderr.includes('not been resumed'));
    }
}
command(1, ['db','init']);
const stable = rows => rows.map(({full_path, ...fields}) => fields);
const first = both(['find','--limit','7','--page-info']);
ok(first.every(page => page.has_more && page.next_cursor));
const last = both(i => ['find','--limit','7','--page-info','--cursor',first[i].next_cursor]);
ok(last.every(page => !page.has_more && page.next_cursor === null));
const rows = first.map((page,i) => stable([...page.items,...last[i].items]));
equal(new Set(rows[0].map(r => r.file_id)).size, 13);
deepStrictEqual(...rows);
deepStrictEqual(...both(['find','--limit','13'], 'jsonl').map(stable));
for (const result of both(['find','--path','no-match-e1'])) deepStrictEqual(result, []);
const status = both(['db','status']);
deepStrictEqual(status.map(s => s.schema_version), [10,11]);
const counts = s => s.storages.map(r => [r.storage_id,r.present_files,r.total_bytes]);
deepStrictEqual(...status.map(counts));
for (const args of [['stats'],['stats','gear'],['stats','photos'],['stats','storage'],['check'],
    ['missing','-l'],['missing','--prune','-n'],['journal','-l'],['journal','--recover','-n'],
    ['trash','-l'],['quarantine','-l'],['db','normalize-lenses','-n'],['duplicates'],
    ['derivatives','-l'],['derivatives','--candidates'],['conflict','-l'],['move','-l'],
    ['benchmark','--db-scale','20']]) both(args);
for (const flags of [['-n'], []]) {
    both(i => ['db','backup',join(folders[i],'snapshot.db'),...flags]);
}
for (const flags of [['-n'], []]) {
    // A backup of a converted catalog does not inherit the cutover authorization.
    for (const i of [0,1]) {
        const args = ['db','restore',join(folders[i],'snapshot.db'),'--to',join(folders[i],'restore.db'),...flags];
        if (i === 0) command(i,args);
        else ok(run(cli[i], ['--config', configs[i], ...args], 1).stderr.includes('cutover authorization'));
    }
    both(i => ['import',join(folders[i],'card'),'--to','hot1',...flags]);
    both(['verify','hot1',...flags]);
    both(['backup','--to','bak','--yes',...flags]);
}
for (const args of [['move','hot1:a1.jpg','warm1','--yes'],['trash','--put','hot1:a0.jpg','--yes'],
                    ['trash','--restore','1','--yes']]) {
    both([...args,'-n']);
    both(args);
}
for (const dir of folders) {
    equal(readFileSync(join(dir,'hot1','a0.jpg'),'utf8'),'synthetic0');
    equal(readFileSync(join(dir,'warm1','a1.jpg'),'utf8'),'synthetic1');
}
both(['scan']);
both(['manifest','export','hot1'],'jsonl');
const manifests = both(i => ['manifest','emit',join(folders[i],'hot1'),'--storage','hot1'],'jsonl');
for (const [i, records] of manifests.entries()) {
    ok(records.length);
    writeFileSync(join(folders[i],'bad.jsonl'), JSON.stringify(records[0])+'\nnot-json\n');
}
for (const result of both(i => ['manifest','import',join(folders[i],'bad.jsonl')],'json',1))
    equal(result.records_rejected,1);
deepStrictEqual(...both(['db','status']).map(counts));
console.log('OK');
