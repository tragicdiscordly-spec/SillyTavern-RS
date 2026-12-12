/*
 * fetch() for generation requests that survives the connection dropping, e.g. when a phone
 * suspends the tab (switching apps, locking the screen). The server keeps generating and
 * keeps the reply (src/endpoints/resumable-generation.js). While the live connection works it
 * is read as usual. As soon as it breaks, goes quiet, or the page comes back to the
 * foreground, the rest is fetched with short polls from the last byte received. Every wait
 * has a timeout, so a connection that died silently (common on iOS) can't hang the reply.
 * Aborting the signal still stops the generation on the server.
 */

const RESUME_URL = '/api/backends/resumable';
/** No data on the live connection for this long: stop trusting it and poll instead. */
const STALL_MS = 20_000;
/** The server answers a poll within a few seconds, so a slower one is a dead connection. */
const POLL_TIMEOUT_MS = 12_000;
/** Polls that fail in a row before giving up. Coming back to the page resets the count. */
const MAX_POLL_FAILURES = 10;
/** Minimum gap between polls that returned data, to batch tokens instead of one request each. */
const POLL_SPACING_MS = 150;

const KICK = Symbol('kick');
const TIMEOUT = Symbol('timeout');
const ABORTED = Symbol('aborted');

/**
 * crypto.randomUUID() needs a secure context, which a phone on http://192.168.x.x isn't.
 * @returns {string}
 */
function createId() {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    return Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
}

/**
 * @param {number} ms
 * @returns {Promise<void>}
 */
function sleep(ms) {
    return new Promise(resolve => setTimeout(resolve, ms));
}

/**
 * Like fetch(), but the response body continues across dropped connections.
 * @param {string} url Endpoint that uses the resumableGeneration middleware
 * @param {RequestInit} [init] Same as for fetch()
 * @returns {Promise<Response>}
 */
export async function resumableFetch(url, init = {}) {
    const userSignal = init.signal ?? null;
    userSignal?.throwIfAborted();

    const id = createId();
    const headers = Object.fromEntries(new Headers(init.headers));
    const doc = globalThis.document;

    /** @type {AbortController|null} */
    let controller = null;
    let received = 0;
    let failures = 0;
    let lastPollAt = 0;
    let finished = false;

    // Resolves when the page comes back to the foreground (or the network returns): every wait
    // below gives up on its connection at that moment instead of trusting it.
    // A kick that happens while nothing is waiting is remembered for the next wait.
    /** @type {() => void} */
    let kick = () => { };
    /** @type {Promise<typeof KICK>} */
    let kicked;
    let pendingKick = false;
    const rearm = () => {
        kicked = new Promise((resolve) => {
            kick = () => {
                pendingKick = true;
                rearm();
                resolve(KICK);
            };
        });
    };
    rearm();

    /** @type {Promise<typeof ABORTED>} */
    const aborted = new Promise(resolve => userSignal?.addEventListener('abort', () => resolve(ABORTED), { once: true }));

    const onComeBack = () => {
        failures = 0;
        kick();
    };
    const onVisibilityChange = () => doc.visibilityState === 'visible' && onComeBack();
    const onUserAbort = () => {
        stopRequest();
        finish();
    };

    userSignal?.addEventListener('abort', onUserAbort, { once: true });
    doc?.addEventListener('visibilitychange', onVisibilityChange);
    globalThis.addEventListener?.('pageshow', onComeBack);
    globalThis.addEventListener?.('online', onComeBack);

    // Ends the job on the server: stops it if it is still running, frees the kept reply if not.
    function finish() {
        if (finished) {
            return;
        }
        finished = true;
        userSignal?.removeEventListener('abort', onUserAbort);
        doc?.removeEventListener('visibilitychange', onVisibilityChange);
        globalThis.removeEventListener?.('pageshow', onComeBack);
        globalThis.removeEventListener?.('online', onComeBack);
        fetch(`${RESUME_URL}/${id}/discard`, { method: 'POST', headers, keepalive: true }).catch(() => { });
    }

    function stopRequest() {
        controller?.abort(new DOMException('Connection replaced', 'AbortError'));
        controller = null;
    }

    /**
     * @param {string} input
     * @param {RequestInit} options
     * @returns {Promise<Response>}
     */
    function request(input, options) {
        stopRequest();
        controller = new AbortController();
        return fetch(input, { ...options, signal: controller.signal });
    }

    /**
     * Waits for a promise, but also returns KICK if the page comes back, or TIMEOUT. Throws if the user aborts.
     * @template T
     * @param {Promise<T>} promise
     * @param {number} [timeoutMs]
     * @returns {Promise<T|typeof KICK|typeof TIMEOUT>}
     */
    async function wait(promise, timeoutMs = 0) {
        // The promise may be abandoned below; its later rejection is expected and must not go unhandled.
        promise.catch(() => { });
        if (userSignal?.aborted) {
            throw userSignal.reason ?? new DOMException('Aborted', 'AbortError');
        }
        if (pendingKick) {
            pendingKick = false;
            return KICK;
        }
        /** @type {any} */
        let timer;
        /** @type {Promise<any>[]} */
        const contenders = [promise, kicked, aborted];
        if (timeoutMs) {
            contenders.push(new Promise(resolve => { timer = setTimeout(resolve, timeoutMs, TIMEOUT); }));
        }
        try {
            const result = await Promise.race(contenders);
            if (result === ABORTED) {
                throw userSignal?.reason ?? new DOMException('Aborted', 'AbortError');
            }
            if (result === KICK) {
                pendingKick = false;
            }
            return result;
        } finally {
            clearTimeout(timer);
        }
    }

    /**
     * Sends the original request.
     * @returns {Promise<Response|null>} The response, or null if the connection failed before it arrived
     */
    async function send() {
        try {
            const result = await wait(request(url, { ...init, headers: { ...headers, 'X-Resumable-Id': id } }));
            if (result === KICK || result === TIMEOUT) {
                stopRequest();
                return null;
            }
            return result;
        } catch (error) {
            if (userSignal?.aborted) {
                throw error;
            }
            return null;
        }
    }

    /**
     * Asks the server for the reply from the last byte received on.
     * @returns {Promise<{ response: Response, state: string, bytes: Uint8Array }|null>} null if the server doesn't know this generation
     */
    async function poll() {
        for (;;) {
            if (failures >= MAX_POLL_FAILURES) {
                throw new Error('Lost the connection to SillyTavern while generating');
            }
            if (failures > 0) {
                await wait(sleep(Math.min(500 * 2 ** (failures - 1), 5000)));
            } else if (Date.now() - lastPollAt < POLL_SPACING_MS) {
                await wait(sleep(POLL_SPACING_MS - (Date.now() - lastPollAt)));
            }
            try {
                const response = await wait(request(`${RESUME_URL}/${id}?offset=${received}`, { cache: 'no-store' }), POLL_TIMEOUT_MS);
                if (response === KICK || response === TIMEOUT) {
                    stopRequest();
                    failures += response === TIMEOUT ? 1 : 0;
                    continue;
                }
                const state = response.headers.get('X-Resumable-State');
                if (!state) {
                    response.body?.cancel().catch(() => { });
                    return null;
                }
                if (state === 'pending') {
                    response.body?.cancel().catch(() => { });
                    failures = 0;
                    continue;
                }
                const buffer = await wait(response.arrayBuffer(), POLL_TIMEOUT_MS);
                if (buffer === KICK || buffer === TIMEOUT) {
                    stopRequest();
                    failures += buffer === TIMEOUT ? 1 : 0;
                    continue;
                }
                failures = 0;
                lastPollAt = Date.now();
                return { response, state, bytes: new Uint8Array(buffer) };
            } catch (error) {
                if (userSignal?.aborted) {
                    throw error;
                }
                failures++;
            }
        }
    }

    /** @type {Response|null} */
    let live;
    /** @type {{ status: number, statusText: string, headers: Headers }} */
    let head;
    /** @type {ReadableStreamDefaultReader<Uint8Array>|null} */
    let reader = null;
    /** @type {Uint8Array[]} */
    const queued = [];
    let jobOver = false;

    try {
        live = await send();
        let resends = 0;
        while (!live) {
            const first = await poll();
            if (first) {
                head = first.response;
                jobOver = first.state !== 'running';
                if (first.bytes.length) {
                    received += first.bytes.length;
                    queued.push(first.bytes);
                }
                break;
            }
            // The server never got the request, so sending it again can't start a second generation.
            if (++resends > 3) {
                throw new Error('Could not reach SillyTavern');
            }
            live = await send();
        }
    } catch (error) {
        stopRequest();
        finish();
        throw error;
    }

    if (live) {
        if (!live.body || [204, 205, 304].includes(live.status)) {
            finish();
            return live;
        }
        head = live;
        reader = live.body.getReader();
    }

    const body = new ReadableStream({
        async pull(stream) {
            try {
                for (;;) {
                    if (queued.length) {
                        stream.enqueue(queued.shift());
                        return;
                    }
                    if (reader) {
                        let result = null;
                        try {
                            result = await wait(reader.read(), STALL_MS);
                        } catch (error) {
                            if (userSignal?.aborted) {
                                throw error;
                            }
                        }
                        if (result && result !== KICK && result !== TIMEOUT) {
                            if (result.done) {
                                finish();
                                stream.close();
                                return;
                            }
                            received += result.value.byteLength;
                            stream.enqueue(result.value);
                            return;
                        }
                        // The live connection broke, went quiet, or the page came back: continue by polling.
                        reader.cancel().catch(() => { });
                        reader = null;
                        stopRequest();
                        continue;
                    }
                    if (jobOver) {
                        finish();
                        stream.close();
                        return;
                    }
                    const next = await poll();
                    if (!next) {
                        throw new Error('SillyTavern no longer has the rest of this reply (was it restarted?)');
                    }
                    jobOver = next.state !== 'running';
                    if (next.bytes.length) {
                        received += next.bytes.length;
                        queued.push(next.bytes);
                    }
                }
            } catch (error) {
                stopRequest();
                finish();
                stream.error(error);
            }
        },
        cancel(reason) {
            finish();
            reader?.cancel(reason).catch(() => { });
            stopRequest();
        },
    });

    return new Response(body, { status: head.status, statusText: head.statusText, headers: head.headers });
}
