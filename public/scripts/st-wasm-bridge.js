// Optional accelerator. `await loaded` for startup, or poll ready() synchronously.
// A null method result means “run the existing client implementation instead”.
let wasm, encoder, decoder;

async function load() {
    try {
        encoder = new TextEncoder();
        decoder = new TextDecoder('utf-8', { fatal: true });
        const response = await fetch('/wasm/st_wasm.wasm');
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        let module;
        if (typeof WebAssembly.instantiateStreaming === 'function') {
            try {
                module = await WebAssembly.instantiateStreaming(response.clone(), {});
            } catch {
                // Static hosts may serve a valid module with a non-WASM MIME type.
            }
        }
        module ??= await WebAssembly.instantiate(await response.arrayBuffer(), {});
        const api = module.instance.exports;
        const names = ['alloc', 'dealloc', 'free_result', 'scan_world_info', 'fuzzy_search',
            'parse_png_card', 'parse_jsonl', 'substitute_macros', 'sha256_hex', 'estimate_tokens'];
        if (!(api.memory instanceof WebAssembly.Memory) || names.some(n => typeof api[`st_${n}`] !== 'function')) {
            throw new Error('incompatible st-wasm exports');
        }
        wasm = api;
        return true;
    } catch (error) {
        console.warn('[st-wasm] accelerator unavailable; using client paths', error);
        return false;
    }
}

// Defer WASM download until after critical UI startup traffic finishes so it never
// competes with /csrf-token, /api/settings/get, or /api/characters/all on mobile.
export const loaded = new Promise((resolve) => {
    const start = () => { load().then(resolve); };
    if (typeof window !== 'undefined' && typeof requestIdleCallback === 'function') {
        setTimeout(() => requestIdleCallback(start, { timeout: 2000 }), 1200);
    } else {
        setTimeout(start, 1200);
    }
});
export const ready = () => wasm !== undefined;

function bytes(value) {
    if (typeof value === 'string') return encoder.encode(value);
    if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    if (value instanceof ArrayBuffer) return new Uint8Array(value);
    throw new TypeError('expected text, an ArrayBuffer or a byte view');
}

function call(name, value, jsonInput = false, rawOutput = false) {
    if (!wasm) return null;
    try {
        const input = bytes(jsonInput ? JSON.stringify(value) : value);
        const len = input.byteLength;
        if (len > 0x7fffffff) return null;
        const ptr = len ? wasm.st_alloc(len) >>> 0 : 0;
        if (len && !ptr) return null;
        let result = 0n;
        try {
            // Either allocation or execution can grow memory and detach old views.
            if (len) new Uint8Array(wasm.memory.buffer, ptr, len).set(input);
            result = wasm[name](ptr, len);
            if (!result) return null;
            const address = Number(BigInt.asUintN(64, result) >> 32n);
            const size = Number(result & 0xffffffffn);
            const text = decoder.decode(new Uint8Array(wasm.memory.buffer, address, size));
            return rawOutput ? text : JSON.parse(text);
        } finally {
            try {
                if (result) wasm.st_free_result(result);
            } finally {
                if (ptr) wasm.st_dealloc(ptr, len);
            }
        }
    } catch (error) {
        // A trapped instance may have unwound without restoring its Rust stack.
        if (error instanceof WebAssembly.RuntimeError) wasm = undefined;
        console.warn(`[st-wasm] ${name} failed; use the client path`, error);
        return null;
    }
}

// Structured methods accept either the ABI request object or positional arguments.
export function scanWorldInfo(haystack, entries) {
    return call('st_scan_world_info', typeof haystack === 'string' ? { haystack, entries } : haystack, true);
}

export function fuzzySearch(query, items, limit = 50) {
    return call('st_fuzzy_search', typeof query === 'string' ? { query, items, limit } : query, true);
}

export function substituteMacros(text, char, user, vars) {
    return call('st_substitute_macros', typeof text === 'string' ? { text, char, user, vars } : text, true);
}

export const parsePngCard = data => call('st_parse_png_card', data);
export const parseJsonl = text => call('st_parse_jsonl', text);
export const sha256Hex = data => call('st_sha256_hex', data, false, true);
export const estimateTokens = text => call('st_estimate_tokens', text);

export const SillyTavernWasm = { ready, loaded, scanWorldInfo, fuzzySearch, parsePngCard, parseJsonl,
    substituteMacros, sha256Hex, estimateTokens };
if (typeof window !== 'undefined') window.SillyTavernWasm ??= SillyTavernWasm;
export default SillyTavernWasm;
