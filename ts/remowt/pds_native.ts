import * as InvalidEndpointId from './generated/InvalidEndpointId.ts';
import {
	errors,
	type Input,
	type Output,
	protobuf,
	utf8_decode,
	utf8_encode,
} from './pds.ts';
import { type Address, addressCodec } from './address.ts';

export {
	pds_bool,
	pds_u16be,
	pds_u32be,
	pds_u8,
	pds_varu64,
	pds_void,
} from '@deltarocks/bifrostlink/pds_native';
export { pds_i32be } from './pds.ts';

const pds_str = {
	serialize(value: string, output: Output): void {
		const bytes = utf8_encode(value);
		protobuf.writeVarint(output, BigInt(bytes.length));
		output.write(bytes);
	},
	deserialize(input: Input): string {
		const len = protobuf.readVarint(input);
		if (len > BigInt(input.remaining())) {
			throw new errors.NotEnoughData.Error();
		}
		return utf8_decode(input.read_bytes(Number(len)));
	},
	size_of(value: string): number {
		const len = utf8_encode(value).length;
		return protobuf.varintSize(BigInt(len)) + len;
	},
};

export const pds_path = pds_str;
export const pds_source = pds_str;

export const pds_endpoint_id = {
	serialize(value: Uint8Array, output: Output): void {
		if (value.length !== 32) {
			throw new InvalidEndpointId.Error();
		}
		output.write(value);
	},
	deserialize(input: Input): Uint8Array {
		return input.read_bytes(32);
	},
	size_of(_value: Uint8Array): number {
		return 32;
	},
};

export const pds_address = {
	serialize(value: Address, output: Output): void {
		addressCodec.encode(value, output);
	},
	deserialize(input: Input): Address {
		return addressCodec.decode(input);
	},
	size_of(value: Address): number {
		switch (value.kind) {
			case 'user':
				return 1;
			case 'agent':
			case 'agentPrivileged':
				return 17;
			case 'plugin':
				return 19;
			case 'ephemeral':
				return value.conn === null ? 17 : 33;
		}
	},
};
