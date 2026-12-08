import type { AddressCodec, RpcOptions } from '@deltarocks/bifrostlink';
import { type Input, type Output, PdsError } from './pds.ts';

export type ConnId = string;

export type Address =
	| { kind: 'user' }
	| { kind: 'agent'; conn: ConnId }
	| { kind: 'agentPrivileged'; conn: ConnId }
	| { kind: 'plugin'; conn: ConnId; id: number }
	| { kind: 'ephemeral'; conn: ConnId | null; id: string };

export const USER: Address = { kind: 'user' };

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export function uuidBytes(uuid: string): Uint8Array {
	const lower = uuid.toLowerCase();
	if (!UUID.test(lower)) {
		throw new PdsError('InvalidValue', `${uuid} is not a uuid`);
	}
	const hex = lower.replaceAll('-', '');
	const out = new Uint8Array(16);
	for (let i = 0; i < 16; i++) {
		out[i] = parseInt(hex.slice(i * 2, i * 2 + 2), 16);
	}
	return out;
}

export function uuidString(bytes: Uint8Array): string {
	const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join(
		'',
	);
	return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${
		hex.slice(16, 20)
	}-${hex.slice(20)}`;
}

export function connOf(address: Address): ConnId | null {
	switch (address.kind) {
		case 'user':
			return null;
		case 'agent':
		case 'agentPrivileged':
		case 'plugin':
		case 'ephemeral':
			return address.conn;
	}
}

export const addressCodec: AddressCodec<Address> = {
	encode(address: Address, output: Output): void {
		switch (address.kind) {
			case 'user':
				output.write_byte(0);
				break;
			case 'agent':
				output.write_byte(1);
				output.write(uuidBytes(address.conn));
				break;
			case 'agentPrivileged':
				output.write_byte(2);
				output.write(uuidBytes(address.conn));
				break;
			case 'plugin':
				if (
					!Number.isInteger(address.id) || address.id < 0 || address.id > 0xffff
				) {
					throw new PdsError('InvalidValue', `plugin id ${address.id}`);
				}
				output.write_byte(3);
				output.write(uuidBytes(address.conn));
				output.write([address.id >> 8, address.id & 0xff]);
				break;
			case 'ephemeral':
				if (address.conn === null) {
					output.write_byte(4);
				} else {
					output.write_byte(5);
					output.write(uuidBytes(address.conn));
				}
				output.write(uuidBytes(address.id));
				break;
		}
	},
	decode(input: Input): Address {
		const conn = () => uuidString(input.read_bytes(16));
		const tag = input.read();
		switch (tag) {
			case 0:
				return { kind: 'user' };
			case 1:
				return { kind: 'agent', conn: conn() };
			case 2:
				return { kind: 'agentPrivileged', conn: conn() };
			case 3: {
				const owner = conn();
				const id = input.read_bytes(2);
				return { kind: 'plugin', conn: owner, id: (id[0] << 8) | id[1] };
			}
			case 4:
				return { kind: 'ephemeral', conn: null, id: conn() };
			case 5: {
				const owner = conn();
				return { kind: 'ephemeral', conn: owner, id: conn() };
			}
			default:
				throw new PdsError('InvalidValue', `address tag ${tag}`);
		}
	},
};

export function importRoute(
	me: Address,
	neighbor: Address,
	to: Address,
	_path: Address[],
): boolean {
	switch (neighbor.kind) {
		case 'user':
			return true;
		case 'agent':
		case 'agentPrivileged':
			if (me.kind === 'user') {
				return (to.kind === 'plugin' || to.kind === 'ephemeral') &&
					connOf(to) === neighbor.conn;
			}
			return true;
		case 'plugin':
		case 'ephemeral':
			return false;
	}
}

export function forward(
	me: Address,
	_arrivedFrom: Address,
	sender: Address,
	receiver: Address,
): boolean {
	return me.kind !== 'user' || connOf(sender) === connOf(receiver);
}

export const rpcOptions: RpcOptions<Address> = {
	codec: addressCodec,
	importRoute,
	forward,
};
