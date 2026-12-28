// Gallery netdisk bridge auto-updating loader (JDownloader Event Scripter, ES5/Rhino).
// Loopback-only, fail-closed SHA-256 + HMAC-SHA256 verification, 5s Java HTTP / postPage fallback.

var GALLERY_TOKEN = "__GALLERY_BRIDGE_TOKEN__";
var GALLERY_BASE_URL = "__GALLERY_BRIDGE_BASE_URL__";
var GALLERY_PROTOCOL = "__GALLERY_BRIDGE_PROTOCOL__";
var GALLERY_LOADER_VERSION = "__GALLERY_BRIDGE_LOADER_VERSION__";
var GALLERY_REQUEST_BUDGET_MS = 5000;
var GALLERY_MAX_RESPONSE_CHARS = 512 * 1024;
var GALLERY_SIGNING_DOMAIN = "gallery-bridge-script-v1";

(function () {
    "use strict";

    var HEX_CHARS = "0123456789abcdef";
    var SHA256_K = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2
    ];

    function str(value) {
        return value === null || value === undefined ? "" : String(value);
    }

    function safeErrorName(err) {
        try {
            if (err && typeof err === "object" && err.name) {
                var clean = String(err.name).replace(/[^A-Za-z0-9_.-]/g, "");
                if (clean) {
                    return clean.slice(0, 48);
                }
            }
        } catch (ignored) {}
        return "error";
    }

    function safeLog(message) {
        try {
            if (typeof log === "function") {
                log("Gallery bridge loader: " + String(message));
            }
        } catch (ignored) {}
    }

    function prop(name, fallback) {
        try {
            if (typeof getProperty !== "function") {
                return fallback;
            }
            var value = getProperty(name, false);
            var text = value === null || value === undefined ? "" : String(value);
            return text || fallback;
        } catch (e) {
            return fallback;
        }
    }

    function setProp(name, value) {
        try {
            if (typeof setProperty === "function") {
                setProperty(name, value, false);
            }
        } catch (ignored) {}
    }

    function normalizeLoopbackBaseUrl(raw) {
        if (typeof raw !== "string") {
            return null;
        }
        var trimmed = raw.replace(/^\s+|\s+$/g, "");
        if (!trimmed) {
            return null;
        }
        if (trimmed.charAt(trimmed.length - 1) === "/") {
            trimmed = trimmed.slice(0, -1);
        }
        var match = /^http:\/\/(127\.0\.0\.1|localhost|\[::1\])(?::([1-9][0-9]{0,4}))?$/i.exec(trimmed);
        if (!match) {
            return null;
        }
        if (match[2]) {
            var port = parseInt(match[2], 10);
            if (!isFinite(port) || port < 1 || port > 65535) {
                return null;
            }
            return "http://" + match[1].toLowerCase() + ":" + String(port);
        }
        return "http://" + match[1].toLowerCase();
    }

    function hasJavaCryptoBase() {
        try {
            return typeof java !== "undefined" && java !== null
                && Boolean(java.lang && java.lang.String)
                && Boolean(java.io && java.io.ByteArrayOutputStream)
                && Boolean(java.security && java.security.MessageDigest);
        } catch (e) {
            return false;
        }
    }

    function hasJavaHttp() {
        try {
            return typeof java !== "undefined" && java !== null
                && Boolean(java.net && java.net.URL)
                && Boolean(java.lang && java.lang.String)
                && Boolean(java.io && java.io.BufferedReader && java.io.InputStreamReader);
        } catch (e) {
            return false;
        }
    }

    function isJavaSandboxError(err) {
        var name = err && err.name ? String(err.name) : "";
        if (name === "SecurityException" || name === "AccessControlException"
            || name === "TypeError" || name === "ReferenceError" || name === "EvaluatorException") {
            return true;
        }
        var text = "";
        try {
            text = String(err);
        } catch (ignored) {}
        return text.indexOf("SecurityException") >= 0
            || text.indexOf("AccessControlException") >= 0
            || text.indexOf("ClassShutter") >= 0
            || text.indexOf("Access to Java class") >= 0;
    }

    function utf8Bytes(text) {
        return new java.lang.String(String(text)).getBytes("UTF-8");
    }

    function utf8EncodeArray(text) {
        var s = String(text);
        var out = [];
        for (var i = 0; i < s.length; i++) {
            var c = s.charCodeAt(i);
            if (c < 0x80) {
                out.push(c);
            } else if (c < 0x800) {
                out.push(0xc0 | (c >> 6));
                out.push(0x80 | (c & 0x3f));
            } else if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length) {
                var low = s.charCodeAt(i + 1);
                if (low >= 0xdc00 && low <= 0xdfff) {
                    var cp = 0x10000 + (((c & 0x3ff) << 10) | (low & 0x3ff));
                    out.push(0xf0 | (cp >> 18));
                    out.push(0x80 | ((cp >> 12) & 0x3f));
                    out.push(0x80 | ((cp >> 6) & 0x3f));
                    out.push(0x80 | (cp & 0x3f));
                    i = i + 1;
                } else {
                    out.push(0xef, 0xbf, 0xbd);
                }
            } else if (c >= 0xd800 && c <= 0xdfff) {
                out.push(0xef, 0xbf, 0xbd);
            } else {
                out.push(0xe0 | (c >> 12));
                out.push(0x80 | ((c >> 6) & 0x3f));
                out.push(0x80 | (c & 0x3f));
            }
        }
        return out;
    }

    function bytesToHex(bytes) {
        var out = [];
        for (var i = 0; i < bytes.length; i++) {
            var v = bytes[i] & 0xff;
            out.push(HEX_CHARS.charAt((v >>> 4) & 0x0f));
            out.push(HEX_CHARS.charAt(v & 0x0f));
        }
        return out.join("");
    }

    // Pure-ES5 FIPS 180-4 SHA-256 returning a 32-element byte array [0..255].
    function sha256Pure(inputBytes) {
        var len = inputBytes.length;
        var paddedLen = ((len + 9 + 63) >> 6) << 6;
        var msg = new Array(paddedLen);
        var i;
        for (i = 0; i < len; i++) {
            msg[i] = inputBytes[i] & 0xff;
        }
        msg[len] = 0x80;
        for (i = len + 1; i < paddedLen - 8; i++) {
            msg[i] = 0;
        }
        var bitLenHi = Math.floor(len / 0x20000000);
        var bitLenLo = (len << 3) >>> 0;
        msg[paddedLen - 8] = (bitLenHi >>> 24) & 0xff;
        msg[paddedLen - 7] = (bitLenHi >>> 16) & 0xff;
        msg[paddedLen - 6] = (bitLenHi >>> 8) & 0xff;
        msg[paddedLen - 5] = bitLenHi & 0xff;
        msg[paddedLen - 4] = (bitLenLo >>> 24) & 0xff;
        msg[paddedLen - 3] = (bitLenLo >>> 16) & 0xff;
        msg[paddedLen - 2] = (bitLenLo >>> 8) & 0xff;
        msg[paddedLen - 1] = bitLenLo & 0xff;

        var h0 = 0x6a09e667 | 0;
        var h1 = 0xbb67ae85 | 0;
        var h2 = 0x3c6ef372 | 0;
        var h3 = 0xa54ff53a | 0;
        var h4 = 0x510e527f | 0;
        var h5 = 0x9b05688c | 0;
        var h6 = 0x1f83d9ab | 0;
        var h7 = 0x5be0cd19 | 0;
        var w = new Array(64);

        for (var offset = 0; offset < paddedLen; offset += 64) {
            for (i = 0; i < 16; i++) {
                var idx = offset + (i << 2);
                w[i] = ((msg[idx] << 24) | (msg[idx + 1] << 16) | (msg[idx + 2] << 8) | msg[idx + 3]) | 0;
            }
            for (i = 16; i < 64; i++) {
                var w15 = w[i - 15];
                var s0 = ((w15 >>> 7) | (w15 << 25)) ^ ((w15 >>> 18) | (w15 << 14)) ^ (w15 >>> 3);
                var w2 = w[i - 2];
                var s1 = ((w2 >>> 17) | (w2 << 15)) ^ ((w2 >>> 19) | (w2 << 13)) ^ (w2 >>> 10);
                w[i] = (w[i - 16] + s0 + w[i - 7] + s1) | 0;
            }
            var a = h0;
            var b = h1;
            var c = h2;
            var d = h3;
            var e = h4;
            var f = h5;
            var g = h6;
            var h = h7;
            for (i = 0; i < 64; i++) {
                var S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
                var ch = (e & f) ^ ((~e) & g);
                var temp1 = (h + S1 + ch + SHA256_K[i] + w[i]) | 0;
                var S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
                var maj = (a & b) ^ (a & c) ^ (b & c);
                var temp2 = (S0 + maj) | 0;
                h = g;
                g = f;
                f = e;
                e = (d + temp1) | 0;
                d = c;
                c = b;
                b = a;
                a = (temp1 + temp2) | 0;
            }
            h0 = (h0 + a) | 0;
            h1 = (h1 + b) | 0;
            h2 = (h2 + c) | 0;
            h3 = (h3 + d) | 0;
            h4 = (h4 + e) | 0;
            h5 = (h5 + f) | 0;
            h6 = (h6 + g) | 0;
            h7 = (h7 + h) | 0;
        }

        var words = [h0, h1, h2, h3, h4, h5, h6, h7];
        var out = [];
        for (i = 0; i < 8; i++) {
            var word = words[i];
            out.push((word >>> 24) & 0xff);
            out.push((word >>> 16) & 0xff);
            out.push((word >>> 8) & 0xff);
            out.push(word & 0xff);
        }
        return out;
    }

    // Pure-ES5 RFC 2104 HMAC-SHA256 returning lowercase 64-char hex.
    function hmacSha256Pure(keyText, msgText) {
        var blockSize = 64;
        var keyBytes = utf8EncodeArray(keyText);
        if (keyBytes.length > blockSize) {
            keyBytes = sha256Pure(keyBytes);
        }
        var msgBytes = utf8EncodeArray(msgText);
        var inner = new Array(blockSize + msgBytes.length);
        var outer = new Array(blockSize + 32);
        var i;
        for (i = 0; i < blockSize; i++) {
            var kb = i < keyBytes.length ? (keyBytes[i] & 0xff) : 0;
            inner[i] = (kb ^ 0x36) & 0xff;
            outer[i] = (kb ^ 0x5c) & 0xff;
        }
        for (i = 0; i < msgBytes.length; i++) {
            inner[blockSize + i] = msgBytes[i] & 0xff;
        }
        var innerDigest = sha256Pure(inner);
        for (i = 0; i < 32; i++) {
            outer[blockSize + i] = innerDigest[i] & 0xff;
        }
        return bytesToHex(sha256Pure(outer));
    }

    function sha256Bytes(javaBytes) {
        var md = java.security.MessageDigest.getInstance("SHA-256");
        md.update(javaBytes);
        return md.digest();
    }

    function sha256Hex(text) {
        if (hasJavaCryptoBase()) {
            try {
                return bytesToHex(sha256Bytes(utf8Bytes(text)));
            } catch (ignored) {}
        }
        return bytesToHex(sha256Pure(utf8EncodeArray(text)));
    }

    function resolveJavaxCrypto() {
        for (var i = 0; i < 2; i++) {
            try {
                var root = i === 0
                    ? (typeof javax !== "undefined" ? javax : null)
                    : (typeof Packages !== "undefined" && Packages ? Packages.javax : null);
                var c = root && root.crypto;
                if (c && c.Mac && c.spec && c.spec.SecretKeySpec) {
                    return c;
                }
            } catch (ignored) {}
        }
        return null;
    }

    function hmacSha256ViaMac(keyBytes, msgBytes) {
        var cryptoPkg = resolveJavaxCrypto();
        if (!cryptoPkg) {
            return null;
        }
        try {
            var mac = cryptoPkg.Mac.getInstance("HmacSHA256");
            var keySpec = new cryptoPkg.spec.SecretKeySpec(keyBytes, "HmacSHA256");
            mac.init(keySpec);
            return bytesToHex(mac.doFinal(msgBytes));
        } catch (e) {
            return null;
        }
    }

    // Pure RFC 2104 HMAC-SHA256 over Java's MessageDigest("SHA-256").
    // Uses ByteArrayOutputStream.write(int) so unsigned 0..255 pad bytes
    // become a real JVM byte[] without Rhino signed-byte overflow issues.
    function hmacSha256ViaDigest(keyBytes, msgBytes) {
        var blockSize = 64;
        var k = keyBytes;
        if (k.length > blockSize) {
            k = sha256Bytes(k);
        }
        var ipadOut = new java.io.ByteArrayOutputStream(blockSize);
        var opadOut = new java.io.ByteArrayOutputStream(blockSize);
        for (var i = 0; i < blockSize; i++) {
            var kb = i < k.length ? (k[i] & 0xff) : 0;
            ipadOut.write((kb ^ 0x36) & 0xff);
            opadOut.write((kb ^ 0x5c) & 0xff);
        }
        var innerMd = java.security.MessageDigest.getInstance("SHA-256");
        innerMd.update(ipadOut.toByteArray());
        innerMd.update(msgBytes);
        var innerDigest = innerMd.digest();

        var outerMd = java.security.MessageDigest.getInstance("SHA-256");
        outerMd.update(opadOut.toByteArray());
        outerMd.update(innerDigest);
        return bytesToHex(outerMd.digest());
    }

    function hmacSha256Hex(key, message) {
        if (hasJavaCryptoBase()) {
            try {
                var keyBytes = utf8Bytes(key);
                var msgBytes = utf8Bytes(message);
                var viaMac = hmacSha256ViaMac(keyBytes, msgBytes);
                if (viaMac !== null) {
                    return viaMac;
                }
                return hmacSha256ViaDigest(keyBytes, msgBytes);
            } catch (ignored) {}
        }
        return hmacSha256Pure(key, message);
    }

    function constantTimeEqual(a, b) {
        if (typeof a !== "string" || typeof b !== "string") {
            return false;
        }
        var left = a.toLowerCase();
        var right = b.toLowerCase();
        var diff = left.length ^ right.length;
        var len = left.length < right.length ? left.length : right.length;
        for (var i = 0; i < len; i++) {
            diff = diff | (left.charCodeAt(i) ^ right.charCodeAt(i));
        }
        return diff === 0 && left.length === 64;
    }

    function verifyBundle(bundle) {
        if (!bundle || typeof bundle !== "object") {
            return false;
        }
        var protocol = str(bundle.protocol_version);
        var version = str(bundle.script_version);
        var revision = str(bundle.script_revision);
        var expectedSha = str(bundle.script_sha256);
        var expectedHmac = str(bundle.hmac_sha256);
        var script = bundle.script;
        if (protocol !== GALLERY_PROTOCOL) {
            return false;
        }
        if (!version || !revision || !expectedSha || !expectedHmac) {
            return false;
        }
        if (typeof script !== "string" || !script) {
            return false;
        }
        try {
            var actualSha = sha256Hex(script);
            if (!constantTimeEqual(actualSha, expectedSha)) {
                return false;
            }
            var signingInput = GALLERY_SIGNING_DOMAIN + "\n"
                + protocol + "\n"
                + version + "\n"
                + revision + "\n"
                + actualSha + "\n"
                + script;
            var actualHmac = hmacSha256Hex(GALLERY_TOKEN, signingInput);
            return constantTimeEqual(actualHmac, expectedHmac);
        } catch (e) {
            return false;
        }
    }

    function readAll(reader, deadline) {
        var chunks = [];
        var total = 0;
        var line = reader.readLine();
        while (line !== null) {
            if (new Date().getTime() > deadline) {
                throw "request budget exhausted";
            }
            var text = String(line);
            total = total + text.length + 1;
            if (total > GALLERY_MAX_RESPONSE_CHARS) {
                throw "response exceeds size limit";
            }
            chunks.push(text);
            line = reader.readLine();
        }
        return chunks.join("\n");
    }

    function parseBundleResponse(raw) {
        if (raw === null || raw === undefined || (typeof raw !== "string" && typeof raw !== "object")) {
            return null;
        }
        var text = String(raw);
        if (!text) {
            return null;
        }
        if (text.length > GALLERY_MAX_RESPONSE_CHARS) {
            safeLog("script bundle response exceeded size limit");
            return null;
        }
        try {
            var parsed = JSON.parse(text);
            return parsed && parsed.ok === true ? parsed : null;
        } catch (e) {
            safeLog("script bundle parse error (" + safeErrorName(e) + ")");
            return null;
        }
    }

    function fetchBundleViaPostPage(endpoint, body) {
        if (typeof postPage !== "function") {
            safeLog("HTTP client unavailable; cannot fetch bridge script");
            return null;
        }
        var raw;
        try {
            raw = postPage(endpoint, body);
        } catch (e) {
            safeLog("postPage script bundle fetch failed (" + safeErrorName(e) + ")");
            return null;
        }
        return parseBundleResponse(raw);
    }

    function fetchBundleViaJava(endpoint, body) {
        var budget = GALLERY_REQUEST_BUDGET_MS;
        var deadline = new Date().getTime() + budget;
        var conn = null;
        var reachedNetwork = false;
        try {
            conn = new java.net.URL(endpoint).openConnection();
            if (typeof conn.setInstanceFollowRedirects === "function") {
                conn.setInstanceFollowRedirects(false);
            }
            conn.setConnectTimeout(budget);
            conn.setReadTimeout(budget);
            conn.setRequestMethod("POST");
            conn.setDoOutput(true);
            conn.setRequestProperty("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8");
            var bytes = new java.lang.String(body).getBytes("UTF-8");
            conn.setFixedLengthStreamingMode(bytes.length);
            reachedNetwork = true;
            var out = conn.getOutputStream();
            try {
                out.write(bytes, 0, bytes.length);
            } finally {
                out.close();
            }
            var code = conn.getResponseCode();
            if (code < 200 || code >= 300) {
                safeLog("script bundle endpoint returned HTTP " + String(code));
                return {fallback: false, bundle: null};
            }
            var stream = conn.getInputStream();
            if (stream === null) {
                return {fallback: false, bundle: null};
            }
            var raw;
            try {
                raw = readAll(
                    new java.io.BufferedReader(new java.io.InputStreamReader(stream, "UTF-8")),
                    deadline
                );
            } finally {
                try { stream.close(); } catch (ignored) {}
            }
            return {fallback: false, bundle: parseBundleResponse(raw)};
        } catch (e) {
            if (e !== "request budget exhausted" && e !== "response exceeds size limit"
                && (!reachedNetwork || isJavaSandboxError(e))
                && typeof postPage === "function") {
                return {fallback: true, bundle: null};
            }
            safeLog("script bundle fetch failed or exceeded the " + String(budget) + " ms budget (" + safeErrorName(e) + ")");
            return {fallback: false, bundle: null};
        } finally {
            if (conn !== null) {
                try { conn.disconnect(); } catch (ignored) {}
            }
        }
    }

    function fetchBundle(baseUrl) {
        var safeBase = normalizeLoopbackBaseUrl(baseUrl);
        if (!safeBase) {
            return null;
        }
        var endpoint = safeBase + "/api/netdisk/bridge/script";
        var body = "token=" + encodeURIComponent(GALLERY_TOKEN)
            + "&base_url=" + encodeURIComponent(safeBase);
        if (str(prop("gallery_bridge_java_http_blocked", "")) !== "1") {
            if (hasJavaHttp()) {
                var viaJava = fetchBundleViaJava(endpoint, body);
                if (!viaJava.fallback) {
                    return viaJava.bundle;
                }
            }
            setProp("gallery_bridge_java_http_blocked", "1");
        }
        return fetchBundleViaPostPage(endpoint, body);
    }

    function loadCachedBundle() {
        var script = str(prop("gallery_bridge_cached_script", ""));
        if (!script) {
            return null;
        }
        return {
            protocol_version: str(prop("gallery_bridge_cached_protocol", "")),
            script_version: str(prop("gallery_bridge_cached_version", "")),
            script_revision: str(prop("gallery_bridge_cached_revision", "")),
            script_sha256: str(prop("gallery_bridge_cached_sha256", "")),
            hmac_sha256: str(prop("gallery_bridge_cached_hmac", "")),
            base_url: str(prop("gallery_bridge_cached_base_url", "")),
            script: script
        };
    }

    function saveCachedBundle(bundle, baseUrl) {
        setProp("gallery_bridge_cached_protocol", str(bundle.protocol_version));
        setProp("gallery_bridge_cached_version", str(bundle.script_version));
        setProp("gallery_bridge_cached_revision", str(bundle.script_revision));
        setProp("gallery_bridge_cached_sha256", str(bundle.script_sha256));
        setProp("gallery_bridge_cached_hmac", str(bundle.hmac_sha256));
        setProp("gallery_bridge_cached_base_url", str(baseUrl));
        setProp("gallery_bridge_cached_script", str(bundle.script));
        setProp("gallery_bridge_server_revision", str(bundle.script_revision));
    }

    function executeBridge(script, allowJava) {
        var runner = new Function(
            "callAPI", "getDownloadLinkByUUID", "postPage",
            "getProperty", "setProperty", "log", "java", script
        );
        runner.call(
            null,
            typeof callAPI !== "undefined" ? callAPI : undefined,
            typeof getDownloadLinkByUUID !== "undefined" ? getDownloadLinkByUUID : undefined,
            typeof postPage !== "undefined" ? postPage : undefined,
            typeof getProperty !== "undefined" ? getProperty : undefined,
            typeof setProperty !== "undefined" ? setProperty : undefined,
            typeof log !== "undefined" ? log : undefined,
            allowJava && typeof java !== "undefined" ? java : undefined
        );
    }

    function main() {
        var baseUrl = normalizeLoopbackBaseUrl(GALLERY_BASE_URL);
        if (!baseUrl) {
            safeLog("rejected non-loopback GALLERY_BASE_URL");
            return;
        }
        if (typeof GALLERY_TOKEN !== "string" || !GALLERY_TOKEN) {
            safeLog("missing pairing token");
            return;
        }

        var cached = loadCachedBundle();
        var cachedValid = cached !== null
            && cached.base_url === baseUrl
            && verifyBundle(cached);
        var serverRevision = str(prop("gallery_bridge_server_revision", ""));

        var activeScript = null;
        if (cachedValid && (!serverRevision || serverRevision === cached.script_revision)) {
            activeScript = cached.script;
        } else {
            var fetched = fetchBundle(baseUrl);
            if (fetched !== null && verifyBundle(fetched)) {
                saveCachedBundle(fetched, baseUrl);
                activeScript = fetched.script;
            } else {
                if (fetched !== null) {
                    safeLog("fetched bridge script failed signature verification");
                }
                if (cachedValid) {
                    safeLog("falling back to verified cached bridge script");
                    activeScript = cached.script;
                } else {
                    safeLog("no verified bridge script available; refusing to run");
                    return;
                }
            }
        }

        var allowJavaHttp = str(prop("gallery_bridge_java_http_blocked", "")) !== "1";
        if (allowJavaHttp && !hasJavaHttp()) {
            setProp("gallery_bridge_java_http_blocked", "1");
            allowJavaHttp = false;
        }

        try {
            executeBridge(activeScript, allowJavaHttp);
        } catch (e) {
            safeLog("bridge script execution error (" + safeErrorName(e) + ")");
        }
    }

    try {
        main();
    } catch (e) {
        safeLog("loader failed (" + safeErrorName(e) + ")");
    }
})();
