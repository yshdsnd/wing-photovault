// Smoke test with the preserved CLI. All catalogs and media are synthetic.
import {execFileSync} from 'node:child_process';
import {mkdirSync, mkdtempSync, readFileSync, writeFileSync} from 'node:fs';
import {join, resolve} from 'node:path';
import {tmpdir} from 'node:os';
import {equal, deepStrictEqual} from 'node:assert/strict';

if (process.argv.length !== 5) throw Error('import-scan.mjs OLD_CLI CLI MIGRATOR');
const [old, cli, tool] = process.argv.slice(2).map(p => resolve(p));
const cwd = mkdtempSync(join(tmpdir(), 'wingpv-import-'));
const media = join(cwd, 'photos');
mkdirSync(media);
const run = (exe, ...args) => JSON.parse(execFileSync(exe, args, {cwd, encoding:'utf8'}));
const db = exe => join(cwd, exe === old ? 'old.db' : 'new.db');
function command(exe, ...args) {
    const config = db(exe) + '.toml';
    writeFileSync(config, '[host]\nid="pc"\nname="PC"\n[general]\ndb_path=' +
        JSON.stringify(db(exe)) + '\n[exif]\nbackend="native"\n[[storages]]\nid="hot"\ntier="hot"\nmedia="ssd"\nroot=' +
        JSON.stringify(media) + '\n');
    return run(exe, '--config', config, '--format', 'json', ...args);
}
const file = name => join(media, name + '.jpg');
writeFileSync(file('stable'), 'unchanged');
writeFileSync(file('changed'), 'old');
command(old, 'db', 'init');
command(old, 'scan', 'hot');
const before = readFileSync(db(old));
command(cli, 'db', 'init');
writeFileSync(file('changed'), 'different');
writeFileSync(file('new'), 'new');
const report = run(tool, '--import', '--json', db(old), db(cli));
console.log(report);
equal(report.unconfirmed, 2);
equal(command(cli, 'db', 'status').total_present_files, 0);
const result = command(cli, 'scan', 'hot');
console.log(result);
equal(result[0].files_skipped, 1);
equal(result[0].files_updated, 1);
equal(result[0].files_added, 1);
equal(result[0].bytes_hashed, 12);
equal(result[0].error_count, 0);
equal(command(cli, 'db', 'status').total_present_files, 3);
deepStrictEqual(readFileSync(db(old)), before);
for (const [name, text] of [['stable','unchanged'], ['changed','different'], ['new','new']])
    equal(readFileSync(file(name),'utf8'), text);
