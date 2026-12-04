// MessagePack with exact 64-bit integers (card #1233).
//
// `@msgpack/msgpack` reads an int64 or uint64 as a Number, which rounds
// any value past 2^53 (9007199254740993 came back as ...992), and refuses
// to write a BigInt ("Unrecognized object"). Here an integer read from 64
// bits stays a Number while it is safe and becomes a BigInt past that; a
// BigInt is written as an int64 or uint64. A value the server sends in 32
// bits or fewer, and every Number the application sends, are unchanged.
import { Decoder, Encoder } from '@msgpack/msgpack';

const MAX_SAFE = BigInt(Number.MAX_SAFE_INTEGER);
const MIN_SAFE = BigInt(Number.MIN_SAFE_INTEGER);
const MAX_U64 = (1n << 64n) - 1n;
const MIN_I64 = -(1n << 63n);

function exact(v: bigint): number | bigint {
    return v >= MIN_SAFE && v <= MAX_SAFE ? Number(v) : v;
}

class ExactDecoder extends (Decoder as any) {
    readU64(this: any): number | bigint {
        const v = this.view.getBigUint64(this.pos);
        this.pos += 8;
        return exact(v);
    }

    readI64(this: any): number | bigint {
        const v = this.view.getBigInt64(this.pos);
        this.pos += 8;
        return exact(v);
    }
}

class ExactEncoder extends (Encoder as any) {
    doEncode(this: any, object: unknown, depth: number): void {
        if (typeof object !== 'bigint') {
            super.doEncode(object, depth);
            return;
        }
        if (object > MAX_U64 || object < MIN_I64) {
            throw new RangeError(`${object} does not fit in 64 bits`);
        }
        this.ensureBufferSizeToWrite(9);
        if (object >= 0n) {
            this.view.setUint8(this.pos, 0xcf);
            this.view.setBigUint64(this.pos + 1, object);
        } else {
            this.view.setUint8(this.pos, 0xd3);
            this.view.setBigInt64(this.pos + 1, object);
        }
        this.pos += 9;
    }
}

// Both are synchronous and reset at each call: one of each is enough.
const decoder: any = new ExactDecoder();
const encoder: any = new ExactEncoder();

export function decode(bytes: Uint8Array): unknown {
    return decoder.decode(bytes);
}

export function encode(value: unknown): Uint8Array {
    return encoder.encode(value);
}
