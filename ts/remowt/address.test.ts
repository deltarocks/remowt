import { assert, assertEquals, assertThrows } from '@std/assert';
import { Input, Output } from './pds.ts';
import {
	type Address,
	addressCodec,
	forward,
	importRoute,
	USER,
} from './address.ts';
import { pds_path, pds_source } from './pds_native.ts';

const CONN = '00112233-4455-6677-8899-aabbccddeeff';
const OTHER = 'ffeeddcc-bbaa-9988-7766-554433221100';
const CONN_BYTES = [
	0x00,
	0x11,
	0x22,
	0x33,
	0x44,
	0x55,
	0x66,
	0x77,
	0x88,
	0x99,
	0xaa,
	0xbb,
	0xcc,
	0xdd,
	0xee,
	0xff,
];
const OTHER_BYTES = [...CONN_BYTES].reverse();

function encode(address: Address): number[] {
	const output = new Output();
	addressCodec.encode(address, output);
	return [...output.into_inner()];
}

function decode(bytes: number[]): Address {
	return addressCodec.decode(new Input(new Uint8Array(bytes)));
}

const agent: Address = { kind: 'agent', conn: CONN };
const privileged: Address = { kind: 'agentPrivileged', conn: CONN };
const plugin: Address = { kind: 'plugin', conn: CONN, id: 0x1234 };
const ephemeral: Address = { kind: 'ephemeral', conn: CONN, id: OTHER };
const loose: Address = { kind: 'ephemeral', conn: null, id: OTHER };

Deno.test('addresses have the bytes of the Rust codec', () => {
	const cases: Array<[Address, number[]]> = [
		[USER, [0]],
		[agent, [1, ...CONN_BYTES]],
		[privileged, [2, ...CONN_BYTES]],
		[plugin, [3, ...CONN_BYTES, 0x12, 0x34]],
		[loose, [4, ...OTHER_BYTES]],
		[ephemeral, [5, ...CONN_BYTES, ...OTHER_BYTES]],
	];
	for (const [address, bytes] of cases) {
		assertEquals(encode(address), bytes);
		assertEquals(decode(bytes), address);
	}
});

Deno.test('malformed addresses are refused', () => {
	assertThrows(() => decode([6]));
	assertThrows(() => decode([1, 0, 1]));
	assertThrows(() => encode({ kind: 'agent', conn: 'not a uuid' }));
	assertThrows(() => encode({ kind: 'plugin', conn: CONN, id: 0x10000 }));
	assertEquals(encode({ kind: 'agent', conn: CONN.toUpperCase() }), [
		1,
		...CONN_BYTES,
	]);
});

Deno.test('the host imports only its own agents plugins and ephemerals', () => {
	const foreignPlugin: Address = { kind: 'plugin', conn: OTHER, id: 1 };
	assert(importRoute(USER, agent, plugin, []));
	assert(importRoute(USER, privileged, ephemeral, []));
	assert(!importRoute(USER, agent, foreignPlugin, []));
	assert(!importRoute(USER, agent, loose, []));
	assert(!importRoute(USER, agent, { kind: 'agent', conn: OTHER }, []));
	assert(!importRoute(USER, plugin, agent, []));
	assert(importRoute(agent, USER, plugin, []));
	assert(importRoute(agent, privileged, plugin, []));
});

Deno.test('the host forwards only within one connection', () => {
	const foreign: Address = { kind: 'agent', conn: OTHER };
	assert(forward(USER, agent, plugin, agent));
	assert(!forward(USER, agent, plugin, foreign));
	assert(!forward(USER, agent, loose, agent));
	assert(forward(agent, USER, plugin, foreign));
});

Deno.test('paths and sources carry a varint length', () => {
	const PATH = `a/${String.fromCharCode(0xe9)}`;
	const output = new Output();
	pds_path.serialize(PATH, output);
	const bytes = output.into_inner();
	assertEquals([...bytes], [4, 0x61, 0x2f, 0xc3, 0xa9]);
	assertEquals(pds_path.size_of(PATH), 5);
	assertEquals(pds_source.deserialize(new Input(bytes)), PATH);
	assertThrows(() =>
		pds_path.deserialize(new Input(new Uint8Array([5, 0x61])))
	);
});
