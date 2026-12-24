import {
	assert,
	assertEquals,
	assertNotEquals,
	assertRejects,
} from '@std/assert';
import { type Duplex, duplexPair, Rpc } from '@deltarocks/bifrostlink';
import { accept, TRUSTED } from '@deltarocks/bifrostlink/hello';
import { type Address, addressCodec, rpcOptions, USER } from './address.ts';
import { remowt } from './generated/mod.ts';
import {
	AGENT_HELLO,
	agentHello,
	connectHost,
	HOST_HELLO,
	HOST_HELLO_LEN,
	type HostLink,
	keepShareMapped,
	MAX_FRAME,
	SessionVersionError,
} from './session.ts';
import { sleep, within } from './testing.ts';

const AGENT: Address = {
	kind: 'agent',
	conn: '00000000-0000-0000-0000-000000000001',
};
const OTHER: Address = {
	kind: 'agentPrivileged',
	conn: '00000000-0000-0000-0000-000000000007',
};
class FakeAgent {
	#reader: ReadableStreamDefaultReader<Uint8Array>;
	#writer: WritableStreamDefaultWriter<Uint8Array>;
	#buf: number[] = [];

	constructor(end: Duplex) {
		this.#reader = end.readable.getReader();
		this.#writer = end.writable.getWriter();
	}

	async read(n: number): Promise<Uint8Array> {
		while (this.#buf.length < n) {
			const { done, value } = await within(this.#reader.read());
			if (done) {
				throw new Error('the host closed the stream');
			}
			this.#buf.push(...value);
		}
		return new Uint8Array(this.#buf.splice(0, n));
	}

	async hostHello(): Promise<bigint> {
		const hello = await this.read(HOST_HELLO_LEN);
		assertEquals(hello.subarray(0, 8), HOST_HELLO);
		return new DataView(hello.buffer).getBigUint64(8);
	}

	async write(bytes: Uint8Array | number[]): Promise<void> {
		await this.#writer.write(new Uint8Array(bytes));
	}

	/** Makes the link inside the session, as an agent does. */
	async link(me: Address): Promise<void> {
		const readable = new ReadableStream<Uint8Array>({
			pull: async (controller) => {
				const header = await this.read(4);
				const len = new DataView(header.buffer).getUint32(0);
				controller.enqueue(await this.read(len));
			},
		}, { highWaterMark: 0 });
		const writable = new WritableStream<Uint8Array>({
			write: async (message) => {
				const header = new Uint8Array(4);
				new DataView(header.buffer).setUint32(0, message.length);
				await this.write(header);
				await this.write(message);
			},
		});
		await within(
			accept({ readable, writable }, {
				codec: addressCodec,
				methods: [TRUSTED],
				me,
				admit: (_, asked) => asked!,
			}),
		);
	}

	async close(): Promise<void> {
		await this.#writer.close().catch(() => {});
		await this.#reader.cancel().catch(() => {});
	}
}

function setUp() {
	const [host, agent] = duplexPair();
	const rpc = new Rpc<Address>(USER, rpcOptions);
	const link = connectHost(rpc, host);
	const fake = new FakeAgent(agent);
	return {
		rpc,
		link,
		fake,
		async [Symbol.asyncDispose]() {
			link.close();
			await fake.close();
			await link.closed.catch(() => {});
			rpc.close();
		},
	};
}

async function linked(link: HostLink, fake: FakeAgent, agent = AGENT) {
	const nonce = await fake.hostHello();
	await fake.write(agentHello(nonce));
	await fake.link(agent);
	assertEquals(await within(link.connected()), agent);
	return nonce;
}

Deno.test('hellos have the bytes of the Rust session', () => {
	const hello = agentHello(0x0102030405060708n);
	assertEquals(hello.subarray(0, 8), AGENT_HELLO);
	assertEquals([...hello.subarray(8)], [1, 2, 3, 4, 5, 6, 7, 8]);
	assert(
		new DataView(HOST_HELLO.buffer).getUint32(0) > MAX_FRAME &&
			new DataView(AGENT_HELLO.buffer).getUint32(0) > MAX_FRAME,
	);
});

Deno.test('the host links to the agent that echoes its nonce', async () => {
	await using t = setUp();
	const nonce = await t.fake.hostHello();
	await t.fake.write([0, 0, 0, 3, 1, 2, 3, 0xfe, 0x72]);
	await t.fake.write(agentHello(nonce + 1n));
	assertEquals(t.link.agent, null);
	const hello = agentHello(nonce);
	for (const byte of hello) {
		await t.fake.write([byte]);
	}
	await t.fake.link(AGENT);
	assertEquals(await within(t.link.connected()), AGENT);
});

function version1(hello: Uint8Array): Uint8Array {
	const old = hello.slice();
	old[7] = 1;
	return old;
}

Deno.test('an agent hello of another version is refused', async () => {
	await using t = setUp();
	const nonce = await t.fake.hostHello();
	await t.fake.write(version1(agentHello(nonce)));
	const refused = await assertRejects(
		() => within(t.link.connected()),
		SessionVersionError,
		'remowt session version mismatch: the agent speaks version 1, this host speaks version 3',
	);
	assertEquals([refused.agentVersion, refused.hostVersion], [1, 3]);
	await assertRejects(() => within(t.link.closed), SessionVersionError);
});

Deno.test('an agent of another version that takes over a session is refused', async () => {
	await using t = setUp();
	await linked(t.link, t.fake);
	await t.fake.write(version1(agentHello(0n)));
	await assertRejects(() => within(t.link.closed), SessionVersionError);
	assertEquals(t.link.agent, null);
});

Deno.test('a hello cut short before its version is skipped', async () => {
	await using t = setUp();
	const nonce = await t.fake.hostHello();
	await t.fake.write(AGENT_HELLO.subarray(0, 7));
	await t.fake.write(agentHello(nonce));
	await t.fake.link(AGENT);
	assertEquals(await within(t.link.connected()), AGENT);
});

Deno.test('the host says hello again until answered', async () => {
	await using t = setUp();
	const first = await t.fake.hostHello();
	const second = await t.fake.hostHello();
	assertNotEquals(first, second);
	await t.fake.write(agentHello(first));
	await t.fake.write(agentHello(second));
	await t.fake.link(AGENT);
	assertEquals(await within(t.link.connected()), AGENT);
});

Deno.test('an agent that starts over is linked again', async () => {
	await using t = setUp();
	const first = await linked(t.link, t.fake);
	await t.fake.write(agentHello(0n));
	const second = await t.fake.hostHello();
	assertNotEquals(first, second);
	assertEquals(t.link.agent, null);
	await t.fake.write(agentHello(second));
	await t.fake.link(OTHER);
	assertEquals(
		await within(t.link.waitFor((a) => a?.kind === 'agentPrivileged')),
		OTHER,
	);
});

Deno.test('an oversize length makes the host start over', async () => {
	await using t = setUp();
	await linked(t.link, t.fake);
	await t.fake.write([0x7f, 0xff, 0xff, 0xff, 1, 2, 3]);
	await t.fake.hostHello();
	assertEquals(t.link.agent, null);
});

Deno.test('requests leave the host as frames', async () => {
	await using t = setUp();
	await linked(t.link, t.fake);
	const abort = new AbortController();
	const client = new remowt.session.Service.Client(t.rpc.remote(AGENT));
	const pinged = client.ping(abort.signal).catch(() => null);
	const header = await t.fake.read(4);
	const len = new DataView(header.buffer).getUint32(0);
	assert(len > 0 && len < 1024, `a frame of ${len} bytes`);
	await t.fake.read(len);
	abort.abort();
	await pinged;
});

Deno.test('the link ends with the stream', async () => {
	await using t = setUp();
	await linked(t.link, t.fake);
	await t.fake.close();
	await within(t.link.closed);
	assertEquals(t.link.agent, null);
});

Deno.test('a broken stream ends the link without an unhandled rejection', async () => {
	const rpc = new Rpc<Address>(USER, rpcOptions);
	const link = connectHost(rpc, {
		readable: new ReadableStream<Uint8Array>({
			start(controller) {
				controller.error(new Error('connection reset'));
			},
		}),
		writable: new WritableStream<Uint8Array>(),
	});
	await assertRejects(() => within(link.closed), Error, 'connection reset');
	await assertRejects(() => link.connected(), Error, 'the link is closed');
	rpc.close();
});

Deno.test('close does not wait for an agent that stopped reading', async () => {
	const [host, agent] = duplexPair();
	const rpc = new Rpc<Address>(USER, rpcOptions);
	const link = connectHost(rpc, host);
	const waiting = link.connected().catch((e: Error) => e.message);
	await sleep(50);
	link.close();
	await within(link.closed);
	assertEquals(await waiting, 'the link is closed');
	await agent.writable.close().catch(() => {});
	await agent.readable.cancel().catch(() => {});
	rpc.close();
});

async function frameWith(fake: FakeAgent, needle: string): Promise<void> {
	const wanted = new TextEncoder().encode(needle);
	while (true) {
		const header = await fake.read(4);
		const body = await fake.read(new DataView(header.buffer).getUint32(0));
		for (let at = 0; at + wanted.length <= body.length; at++) {
			if (wanted.every((byte, i) => body[at + i] === byte)) {
				return;
			}
		}
	}
}

Deno.test('the share secret goes to every new session', async () => {
	await using t = setUp();
	const results: unknown[] = [];
	const stop = keepShareMapped(
		t.rpc,
		t.link,
		'hunter2',
		(_agent, result) => results.push(result),
	);
	await linked(t.link, t.fake);
	await within(frameWith(t.fake, 'hunter2'));
	await t.fake.write(agentHello(0n));
	const second = await t.fake.hostHello();
	await t.fake.write(agentHello(second));
	await t.fake.link(OTHER);
	assertEquals(
		await within(t.link.waitFor((a) => a?.kind === 'agentPrivileged')),
		OTHER,
	);
	await within(frameWith(t.fake, 'hunter2'));
	stop();
});

Deno.test('the share secret goes at once to a session that is already up', async () => {
	await using t = setUp();
	await linked(t.link, t.fake);
	const stop = keepShareMapped(t.rpc, t.link, 'hunter2');
	await within(frameWith(t.fake, 'hunter2'));
	stop();
});

Deno.test('a peer that is no agent ends the link', async () => {
	await using t = setUp();
	const nonce = await t.fake.hostHello();
	await t.fake.write(agentHello(nonce));
	const linking = t.fake.link({ kind: 'plugin', conn: AGENT.conn, id: 1 });
	await assertRejects(
		() => within(t.link.closed),
		Error,
		"plugin isn't an agent",
	);
	await linking.catch(() => {});
	assertEquals(t.link.agent, null);
});
