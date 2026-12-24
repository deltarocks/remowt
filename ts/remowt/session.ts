import type { Duplex, Port, Rpc } from '@deltarocks/bifrostlink';
import {
	connect,
	HelloError,
	type Link,
	TRUSTED,
} from '@deltarocks/bifrostlink/hello';
import { type Address, addressCodec } from './address.ts';
import { remowt } from './generated/mod.ts';

export const HOST_HELLO = new Uint8Array([
	0xff,
	0x72,
	0x6d,
	0x77,
	0x74,
	0x2d,
	0x68,
	0x03,
]);
export const AGENT_HELLO = new Uint8Array([
	0xfe,
	0x72,
	0x6d,
	0x77,
	0x74,
	0x2d,
	0x61,
	0x03,
]);
export const SESSION_VERSION = HOST_HELLO[7];
const AGENT_MAGIC = AGENT_HELLO.subarray(0, 7);
export const HOST_HELLO_LEN = 16;
export const AGENT_HELLO_LEN = 16;
export const MAX_FRAME = 64 << 20;
export const HANDSHAKE_RETRY_MS = 3000;

function hello(magic: Uint8Array, nonce: bigint): Uint8Array {
	const out = new Uint8Array(HOST_HELLO_LEN);
	out.set(magic);
	new DataView(out.buffer).setBigUint64(8, nonce);
	return out;
}

export function hostHello(nonce: bigint): Uint8Array {
	return hello(HOST_HELLO, nonce);
}

export function agentHello(echo: bigint): Uint8Array {
	return hello(AGENT_HELLO, echo);
}

function echoOf(hello: Uint8Array): bigint {
	return new DataView(hello.buffer, hello.byteOffset).getBigUint64(8);
}

export class SessionVersionError extends Error {
	override name = 'SessionVersionError';
	readonly agentVersion: number;
	readonly hostVersion = SESSION_VERSION;

	constructor(agentVersion: number) {
		super(
			`remowt session version mismatch: the agent speaks version ${agentVersion}, this host speaks version ${SESSION_VERSION}`,
		);
		this.agentVersion = agentVersion;
	}
}

function startsHello(byte: number): boolean {
	return byte === HOST_HELLO[0] || byte === AGENT_HELLO[0];
}

function otherVersion(bytes: Uint8Array, hello: Uint8Array): number | null {
	const version = bytes[7];
	return startsWith(bytes, hello.subarray(0, 7)) && version !== hello[7] &&
			!startsHello(version)
		? version
		: null;
}

function startsWith(bytes: Uint8Array, prefix: Uint8Array, at = 0): boolean {
	if (bytes.length - at < prefix.length) {
		return false;
	}
	for (let i = 0; i < prefix.length; i++) {
		if (bytes[at + i] !== prefix[i]) {
			return false;
		}
	}
	return true;
}

function indexOf(bytes: Uint8Array, needle: Uint8Array): number {
	for (let at = 0; at + needle.length <= bytes.length; at++) {
		if (startsWith(bytes, needle, at)) {
			return at;
		}
	}
	return -1;
}

function randomNonce(): bigint {
	const bytes = crypto.getRandomValues(new Uint8Array(8));
	return new DataView(bytes.buffer).getBigUint64(0);
}

function frame(msg: Uint8Array): Uint8Array {
	if (msg.length > MAX_FRAME) {
		throw new Error(`message of ${msg.length} bytes is over the frame limit`);
	}
	const out = new Uint8Array(4 + msg.length);
	new DataView(out.buffer).setUint32(0, msg.length);
	out.set(msg, 4);
	return out;
}

class Buffer {
	#data = new Uint8Array(4096);
	#start = 0;
	#end = 0;

	get bytes(): Uint8Array {
		return this.#data.subarray(this.#start, this.#end);
	}

	get length(): number {
		return this.#end - this.#start;
	}

	append(chunk: Uint8Array): void {
		if (this.#end + chunk.length > this.#data.length) {
			const length = this.length;
			if (length + chunk.length <= this.#data.length) {
				this.#data.copyWithin(0, this.#start, this.#end);
			} else {
				let capacity = this.#data.length * 2;
				while (capacity < length + chunk.length) {
					capacity *= 2;
				}
				const data = new Uint8Array(capacity);
				data.set(this.bytes);
				this.#data = data;
			}
			this.#start = 0;
			this.#end = length;
		}
		this.#data.set(chunk, this.#end);
		this.#end += chunk.length;
	}

	consume(n: number): Uint8Array {
		const taken = this.#data.slice(this.#start, this.#start + n);
		this.#start += n;
		if (this.#start === this.#end) {
			this.#start = 0;
			this.#end = 0;
		}
		return taken;
	}
}

type Event =
	| { kind: 'data'; bytes: Uint8Array }
	| { kind: 'eof'; error?: unknown }
	| { kind: 'portClosed'; epoch: number }
	| { kind: 'linked'; epoch: number; link: Link<Address> }
	| { kind: 'notLinked'; epoch: number; error: unknown }
	| { kind: 'retry'; epoch: number }
	| { kind: 'stop' };

class Events {
	#items: Event[] = [];
	#waiter: ((event: Event) => void) | null = null;

	push(event: Event): void {
		const waiter = this.#waiter;
		if (waiter !== null) {
			this.#waiter = null;
			waiter(event);
		} else {
			this.#items.push(event);
		}
	}

	next(): Promise<Event> {
		const item = this.#items.shift();
		if (item !== undefined) {
			return Promise.resolve(item);
		}
		return new Promise((resolve) => this.#waiter = resolve);
	}
}

type Session = {
	/** `null` until the link is made. */
	agent: Address | null;
	epoch: number;
	deliver: (msg: Uint8Array) => void;
	end: () => void;
};

class Writer {
	#writer: WritableStreamDefaultWriter<Uint8Array>;
	#chain: Promise<void> = Promise.resolve();
	#epoch = 0;
	#broken = false;

	constructor(writable: WritableStream<Uint8Array>) {
		this.#writer = writable.getWriter();
	}

	nextEpoch(): number {
		return ++this.#epoch;
	}

	send(epoch: number, bytes: Uint8Array): Promise<void> {
		const sent = this.#chain.then(async () => {
			if (this.#broken || epoch < this.#epoch) {
				return;
			}
			try {
				await this.#writer.write(bytes);
			} catch {
				this.#broken = true;
			}
		});
		this.#chain = sent;
		return sent;
	}

	close(): void {
		this.#broken = true;
		this.#writer.abort().catch(() => {});
	}
}

export type Stream = Duplex & { close?(): void };

function closeQuietly(stream: Stream): void {
	try {
		stream.close?.();
	} catch (_) {
		return;
	}
}

export class HostLink {
	readonly #rpc: Rpc<Address>;
	readonly #stream: Stream;
	readonly #events = new Events();
	readonly #writer: Writer;
	readonly #listeners = new Set<() => void>();
	readonly #sessionListeners = new Set<(agent: Address) => void>();
	readonly #reader: ReadableStreamDefaultReader<Uint8Array>;
	#agent: Address | null = null;
	#session: Session | null = null;
	readonly #buf = new Buffer();
	#nonce = 0n;
	#helloEpoch = 0;
	#timer: ReturnType<typeof setTimeout> | null = null;
	#stopped = false;
	#failure: Error | null = null;
	readonly closed: Promise<void>;

	constructor(rpc: Rpc<Address>, stream: Stream) {
		this.#rpc = rpc;
		this.#stream = stream;
		this.#writer = new Writer(stream.writable);
		this.#reader = stream.readable.getReader();
		this.#pump();
		this.closed = this.#run();
		this.closed.catch(() => {});
	}

	get agent(): Address | null {
		return this.#agent;
	}

	waitFor(
		predicate: (agent: Address | null) => boolean,
		signal?: AbortSignal,
	): Promise<Address | null> {
		if (predicate(this.#agent)) {
			return Promise.resolve(this.#agent);
		}
		if (this.#stopped) {
			return Promise.reject(this.#closedError());
		}
		return new Promise((resolve, reject) => {
			const check = () => {
				if (this.#stopped && !predicate(this.#agent)) {
					done();
					reject(this.#closedError());
				} else if (predicate(this.#agent)) {
					done();
					resolve(this.#agent);
				}
			};
			const abort = () => {
				done();
				reject(signal?.reason);
			};
			const done = () => {
				this.#listeners.delete(check);
				signal?.removeEventListener('abort', abort);
			};
			if (signal?.aborted) {
				abort();
				return;
			}
			this.#listeners.add(check);
			signal?.addEventListener('abort', abort, { once: true });
		});
	}

	#closedError(): Error {
		return this.#failure ?? new Error('the link is closed');
	}

	#refuse(agentVersion: number): Error {
		return this.#fail(new SessionVersionError(agentVersion));
	}

	#fail(error: Error): Error {
		this.#failure = error;
		return error;
	}

	onSession(listener: (agent: Address) => void): () => void {
		this.#sessionListeners.add(listener);
		return () => this.#sessionListeners.delete(listener);
	}

	async connected(signal?: AbortSignal): Promise<Address> {
		return (await this.waitFor((agent) => agent !== null, signal))!;
	}

	close(): void {
		this.#events.push({ kind: 'stop' });
	}

	async [Symbol.asyncDispose](): Promise<void> {
		this.close();
		await this.closed.catch(() => {});
	}

	async #pump(): Promise<void> {
		try {
			while (true) {
				const { done, value } = await this.#reader.read();
				if (done) {
					break;
				}
				this.#events.push({ kind: 'data', bytes: value });
			}
			this.#events.push({ kind: 'eof' });
		} catch (error) {
			this.#events.push({ kind: 'eof', error });
		}
	}

	#setAgent(agent: Address | null): void {
		this.#agent = agent;
		for (const listener of [...this.#listeners]) {
			listener();
		}
	}

	#sayHello(): void {
		this.#nonce = randomNonce();
		this.#helloEpoch = this.#writer.nextEpoch();
		this.#writer.send(this.#helloEpoch, hostHello(this.#nonce));
		this.#armRetry();
	}

	#armRetry(): void {
		this.#clearRetry();
		const epoch = this.#helloEpoch;
		this.#timer = setTimeout(() => {
			this.#timer = null;
			this.#events.push({ kind: 'retry', epoch });
		}, HANDSHAKE_RETRY_MS);
	}

	#clearRetry(): void {
		if (this.#timer !== null) {
			clearTimeout(this.#timer);
			this.#timer = null;
		}
	}

	#startSession(): void {
		this.#clearRetry();
		const epoch = this.#writer.nextEpoch();
		let controller!: ReadableStreamDefaultController<Uint8Array>;
		let ended = false;
		const closedByLink = () => {
			if (!ended) {
				this.#events.push({ kind: 'portClosed', epoch });
			}
		};
		const port: Port = {
			readable: new ReadableStream<Uint8Array>({
				start(c) {
					controller = c;
				},
				cancel: closedByLink,
			}),
			writable: new WritableStream<Uint8Array>({
				write: (msg) => this.#writer.send(epoch, frame(msg)),
				close: closedByLink,
				abort: closedByLink,
			}),
		};
		this.#session = {
			agent: null,
			epoch,
			deliver: (msg) => {
				if (!ended) {
					controller.enqueue(msg);
				}
			},
			end: () => {
				if (ended) {
					return;
				}
				ended = true;
				try {
					controller.close();
				} catch {
					return;
				}
			},
		};
		connect(port, {
			codec: addressCodec,
			methods: [TRUSTED],
			me: this.#rpc.me,
		}).then(
			(link) => this.#events.push({ kind: 'linked', epoch, link }),
			(error) => this.#events.push({ kind: 'notLinked', epoch, error }),
		);
	}

	#linked(session: Session, link: Link<Address>): void {
		const agent = link.peer;
		if (agent.kind !== 'agent' && agent.kind !== 'agentPrivileged') {
			throw this.#fail(new Error(`${agent.kind} isn't an agent`));
		}
		this.#rpc.replaceLink(link);
		session.agent = agent;
		this.#setAgent(agent);
		for (const listener of [...this.#sessionListeners]) {
			queueMicrotask(() => listener(agent));
		}
	}

	#endSession(): void {
		const session = this.#session;
		if (session === null) {
			return;
		}
		this.#session = null;
		session.end();
		if (session.agent !== null) {
			this.#rpc.removeDirect(session.agent);
			this.#setAgent(null);
		}
	}

	#startOver(): void {
		this.#endSession();
		this.#sayHello();
	}

	#process(): void {
		const buf = this.#buf;
		while (true) {
			if (this.#session === null) {
				const at = indexOf(buf.bytes, AGENT_MAGIC);
				if (at < 0) {
					const keep = AGENT_MAGIC.length - 1;
					if (buf.length > keep) {
						buf.consume(buf.length - keep);
					}
					return;
				}
				buf.consume(at);
				if (buf.length <= AGENT_MAGIC.length) {
					return;
				}
				if (startsHello(buf.bytes[AGENT_MAGIC.length])) {
					buf.consume(AGENT_MAGIC.length);
					continue;
				}
				if (buf.length < AGENT_HELLO_LEN) {
					return;
				}
				const bytes = buf.consume(AGENT_HELLO_LEN);
				const theirs = otherVersion(bytes, AGENT_HELLO);
				if (theirs !== null) {
					throw this.#refuse(theirs);
				}
				if (echoOf(bytes) === this.#nonce) {
					this.#startSession();
				}
				continue;
			}
			if (buf.length < 4) {
				return;
			}
			const bytes = buf.bytes;
			if (bytes[0] === 0xff) {
				if (buf.length < HOST_HELLO_LEN) {
					return;
				}
				if (startsWith(bytes, HOST_HELLO)) {
					buf.consume(HOST_HELLO_LEN);
				}
				this.#startOver();
				continue;
			}
			if (bytes[0] === 0xfe) {
				if (buf.length < AGENT_HELLO_LEN) {
					return;
				}
				const theirs = otherVersion(bytes, AGENT_HELLO);
				if (theirs !== null) {
					throw this.#refuse(theirs);
				}
				if (startsWith(bytes, AGENT_HELLO)) {
					buf.consume(AGENT_HELLO_LEN);
				}
				this.#startOver();
				continue;
			}
			const len = new DataView(bytes.buffer, bytes.byteOffset).getUint32(0);
			if (len > MAX_FRAME) {
				this.#startOver();
				continue;
			}
			if (buf.length < 4 + len) {
				return;
			}
			buf.consume(4);
			this.#session.deliver(buf.consume(len));
		}
	}

	async #run(): Promise<void> {
		this.#sayHello();
		try {
			while (true) {
				const event = await this.#events.next();
				switch (event.kind) {
					case 'data':
						this.#buf.append(event.bytes);
						this.#process();
						break;
					case 'portClosed':
						// While linking, the reason follows.
						if (
							this.#session?.epoch === event.epoch &&
							this.#session.agent !== null
						) {
							this.#startOver();
						}
						break;
					case 'linked':
						if (this.#session?.epoch === event.epoch) {
							this.#linked(this.#session, event.link);
						}
						break;
					case 'notLinked':
						if (this.#session?.epoch !== event.epoch) {
							break;
						}
						if (
							event.error instanceof HelloError &&
							(event.error.code === 'closed' ||
								event.error.code === 'timed_out')
						) {
							this.#startOver();
							break;
						}
						throw this.#fail(
							event.error instanceof Error
								? event.error
								: new Error(String(event.error)),
						);
					case 'retry':
						if (this.#session === null && event.epoch === this.#helloEpoch) {
							this.#sayHello();
						}
						break;
					case 'eof':
						if (event.error !== undefined) {
							throw event.error;
						}
						return;
					case 'stop':
						await this.#reader.cancel().catch(() => {});
						return;
				}
			}
		} finally {
			this.#stopped = true;
			this.#clearRetry();
			this.#endSession();
			this.#writer.close();
			closeQuietly(this.#stream);
			for (const listener of [...this.#listeners]) {
				listener();
			}
		}
	}
}

export function connectHost(rpc: Rpc<Address>, stream: Stream): HostLink {
	return new HostLink(rpc, stream);
}

export type ShareResult = remowt.guest.Service.map_share.Response.Ty;

export function keepShareMapped(
	rpc: Rpc<Address>,
	link: HostLink,
	secret: string,
	onResult?: (agent: Address, result: ShareResult | Error) => void,
): () => void {
	const send = (agent: Address) => {
		new remowt.guest.Service.Client(rpc.remote(agent)).map_share({ secret })
			.then(
				(result) => onResult?.(agent, result),
				(error) =>
					onResult?.(
						agent,
						error instanceof Error ? error : new Error(String(error)),
					),
			);
	};
	const stop = link.onSession(send);
	if (link.agent !== null) {
		send(link.agent);
	}
	return stop;
}

export function serveKeepalive(rpc: Rpc<Address>): void {
	remowt.session.Service.register_endpoints({ ping: () => null }, rpc);
}
