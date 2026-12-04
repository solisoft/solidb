// The shared conformance cases (../../conformance/cases.json, card #1233),
// replayed through this SDK. One line per case; exit status 1 when one fails.
import * as fs from 'fs';
import * as path from 'path';
import { Client } from '../src';

const HOST = process.env.SOLIDB_HOST || '127.0.0.1';
const PORT = parseInt(process.env.SOLIDB_PORT || '6745');
const USER = process.env.SOLIDB_USER || 'admin';
const PASSWORD = process.env.SOLIDB_PASSWORD || 'admin';
const CASES = process.env.SOLIDB_CASES || path.join(__dirname, '../../conformance/cases.json');

// Integers past 2^53 are read as BigInt, from their source text: a plain
// JSON.parse would round them before any comparison.
function parseCases(text: string): any {
    return (JSON.parse as any)(text, (_k: string, v: any, ctx: any) =>
        typeof v === 'number' && !Number.isSafeInteger(v) && /^-?\d+$/.test(ctx?.source ?? '')
            ? BigInt(ctx.source)
            : v,
    );
}

// Numbers compare by value whether they come as number or BigInt.
function same(a: any, b: any): boolean {
    const num = (x: any) => typeof x === 'number' || typeof x === 'bigint';
    if (num(a) && num(b)) {
        if (typeof a === 'bigint' || typeof b === 'bigint') {
            try {
                return BigInt(a) === BigInt(b);
            } catch {
                return false; // a fraction against a BigInt
            }
        }
        return a === b;
    }
    if (Array.isArray(a) || Array.isArray(b)) {
        return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((x, i) => same(x, b[i]));
    }
    if (a && b && typeof a === 'object' && typeof b === 'object') {
        const ka = Object.keys(a).sort();
        const kb = Object.keys(b).sort();
        return same(ka, kb) && ka.every((k) => same(a[k], b[k]));
    }
    return a === b;
}

// Every field of `expected` is in `got`, with the same value.
function contains(got: any, expected: any): boolean {
    return got && typeof got === 'object' && Object.keys(expected).every((k) => same(got[k], expected[k]));
}

function show(v: any): string {
    return JSON.stringify(v, (_k, x) => (typeof x === 'bigint' ? `${x}n` : x));
}

async function runStep(client: Client, db: string, step: any, tx: { id: string | null }): Promise<any> {
    switch (step.op) {
        case 'create_collection':
            return client.createCollection(db, step.collection);
        case 'insert':
            return client.insert(db, step.collection, step.doc);
        case 'get':
            return client.get(db, step.collection, step.key);
        case 'update':
            return client.update(db, step.collection, step.key, step.doc, true);
        case 'delete':
            return client.delete(db, step.collection, step.key);
        case 'query':
            return client.query(db, step.sdbql, step.bind_vars || {});
        case 'create_index':
            return client.sendCommand('create_index', {
                database: db,
                collection: step.collection,
                name: step.name,
                fields: step.fields,
                unique: !!step.unique,
            });
        case 'begin':
            tx.id = await client.beginTransaction(db);
            return;
        case 'commit':
            await client.commitTransaction(tx.id!);
            tx.id = null;
            return;
        case 'rollback':
            await client.rollbackTransaction(tx.id!);
            tx.id = null;
            return;
        case 'auth': {
            const other = new Client(HOST, PORT);
            await other.connect();
            try {
                await other.auth('_system', step.user, step.password);
            } finally {
                other.close();
            }
            return;
        }
        default:
            throw new Error(`unknown op ${step.op}`);
    }
}

// Why `got` does not answer `step`, or null.
function judge(step: any, got: any): string | null {
    if (step.expect !== undefined && !contains(got, step.expect)) {
        return `got ${show(got)}, expected at least ${show(step.expect)}`;
    }
    if (step.expect_rows !== undefined && !same(got, step.expect_rows)) {
        return `got rows ${show(got)}, expected ${show(step.expect_rows)}`;
    }
    if (step.expect_count !== undefined) {
        if (!Array.isArray(got) || got.length !== step.expect_count) {
            return `got ${Array.isArray(got) ? got.length : show(got)} row(s), expected ${step.expect_count}`;
        }
        if (step.expect_first !== undefined && !same(got[0], step.expect_first)) {
            return `first row ${show(got[0])}, expected ${show(step.expect_first)}`;
        }
        if (step.expect_last !== undefined && !same(got[got.length - 1], step.expect_last)) {
            return `last row ${show(got[got.length - 1])}, expected ${show(step.expect_last)}`;
        }
    }
    return null;
}

async function runCase(c: any): Promise<string | null> {
    const client = new Client(HOST, PORT);
    await client.connect();
    const db = `conformance_js_${c.name}`;
    try {
        await client.auth('_system', USER, PASSWORD);
        try {
            await client.deleteDatabase(db);
        } catch {
            // not there yet
        }
        await client.createDatabase(db);
        const tx = { id: null as string | null };
        for (const [i, step] of c.steps.entries()) {
            let got: any;
            try {
                got = await runStep(client, db, step, tx);
            } catch (e: any) {
                const message = String(e?.message ?? e);
                if (step.error !== undefined && message.toLowerCase().includes(step.error.toLowerCase())) {
                    continue;
                }
                return `step ${i + 1} (${step.op}): ${step.error !== undefined ? `error "${message}" does not say "${step.error}"` : `failed: ${message}`}`;
            }
            if (step.error !== undefined) {
                return `step ${i + 1} (${step.op}): answered ${show(got)}, expected an error saying "${step.error}"`;
            }
            const why = judge(step, got);
            if (why) {
                return `step ${i + 1} (${step.op}): ${why}`;
            }
        }
        return null;
    } finally {
        try {
            await client.deleteDatabase(db);
        } catch {
            // left for the next run to drop
        }
        client.close();
    }
}

async function main() {
    const { cases } = parseCases(fs.readFileSync(CASES, 'utf8'));
    let failed = 0;
    for (const c of cases) {
        const why = await runCase(c).catch((e) => `crashed: ${e?.message ?? e}`);
        if (why) {
            failed++;
            console.log(`FAIL ${c.name}: ${why}`);
        } else {
            console.log(`ok ${c.name}`);
        }
    }
    console.log(`${cases.length - failed} of ${cases.length} conformance case(s) pass`);
    process.exit(failed ? 1 : 0);
}

main();
