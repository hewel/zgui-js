use super::common::BridgeFixture;

#[test]
fn numeric_sort_preserves_ties_offsets_and_output_identity() {
    let mut fx = BridgeFixture::new(71, 100);
    fx.script(r#"
        const sort = __zgui.sortNumericIndices;
        function check(keys, descending, expected) {
            const n = expected.length;
            const storage = new Uint32Array(n + 3).fill(99);
            const large = storage.subarray(1);
            const result = sort(n, keys, descending, large);
            if (result.buffer !== storage.buffer || result.byteOffset !== 4 || result.length !== n ||
                storage[0] !== 99 || storage[n+1] !== 99 || result.join() !== expected.join())
                throw Error('prefix: ' + result.join());
            if (sort(n, keys, descending, result) !== result) throw Error('identity');
            const fresh = sort(n, keys, descending);
            if (!(fresh instanceof Uint32Array) || fresh.join() !== expected.join()) throw Error('fresh');
        }
        check(new Uint32Array(), false, []);
        check(new Uint32Array([3]), true, [0]);
        check(new Int32Array([2,2,2]), true, [0,1,2]);
        const floats = new Float64Array([88,NaN,1.5,-0,-Infinity,0,-2.25,Infinity,NaN,1.5,-88]).subarray(1);
        check(floats, false, [3,5,2,4,1,8,6,0,7]);
        check(floats, true, [6,1,8,2,4,5,3,0,7]);
        if (!Object.is(floats[2], -0)) throw Error('modified keys');
        for (const Type of [Uint32Array,Int32Array,Float64Array]) {
            const keys = new Type(258).subarray(1);
            for (let i = 0; i < keys.length; i++) keys[i] = Math.imul(i % 139, 2654435761) / (Type === Float64Array ? 7 : 1);
            keys[0] = 0xffffffff; keys[1] = -2147483648; keys[2] = 2147483647;
            for (const desc of [true,false]) {
                const ids = Array.from({length: keys.length}, (_, i) => i);
                check(keys, desc, ids.sort((a,b) => (keys[a]-keys[b]) * (desc ? -1 : 1) || a-b));
            }
        }
        const both = new Uint32Array([3,1,2,0,0,0]);
        sort(3, both, false, both.subarray(3));
        if (both.join() !== '3,1,2,1,2,0') throw Error('disjoint views');
        'ok';
    "#);
}

#[test]
fn numeric_sort_rejects_bad_views_before_writing() {
    let mut fx = BridgeFixture::new(72, 100);
    fx.script(r#"
        const sort = __zgui.sortNumericIndices;
        function reject(...args) {
            try { sort(...args); } catch (e) { if (e instanceof RangeError) return; throw e; }
            throw Error('expected RangeError');
        }
        const keys = new Uint32Array([11,10,9,8]);
        for (const count of [-1,1.5,NaN,Infinity,4294967295,4294967296,5]) reject(count, keys, false);
        reject(2, keys, 1);
        reject(2, [], false);
        reject(2, new Float32Array(2), false);
        reject(2, keys, false, new Int32Array(2));
        reject(2, keys, false, new Uint32Array(1));
        reject(2, keys, false, keys);
        reject(2, new Float64Array(keys.buffer), false, keys.subarray(1));
        reject(2, keys.subarray(1), false, keys);
        if (keys.join() !== '11,10,9,8') throw Error('corrupted input');
        const detached = new Uint32Array(2);
        detached.buffer.transfer();
        for (const view of [detached,new Uint32Array(new SharedArrayBuffer(8)),
                            new Uint32Array(new ArrayBuffer(8,{maxByteLength:16}))]) {
            reject(2, view, false);
            reject(2, keys, false, view);
        }
        reject(2, keys, false, new Uint32Array(new ArrayBuffer(8).transferToImmutable()));
        'ok';
    "#);
}
