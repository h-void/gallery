// Gallery netdisk bridge — JDownloader Event Scripter (Interval 10000 ms, strict ES5/Rhino).
// Scoped to "gallery-" packages only; all IDs pass safeId() (2^53); 5s Java HTTP budget w/ postPage fallback.

var GALLERY_TOKEN = "__GALLERY_BRIDGE_TOKEN__";
var GALLERY_URL = "__GALLERY_BRIDGE_URL__";
var GALLERY_PROTOCOL = "__GALLERY_BRIDGE_PROTOCOL__";
var GALLERY_SCRIPT_VERSION = "__GALLERY_BRIDGE_SCRIPT_VERSION__";
var GALLERY_PACKAGE_PREFIX = "gallery-";
var GALLERY_PAGE_SIZE = 100;
var GALLERY_PAGES_PER_TICK = 3;
var GALLERY_MAX_PAGES = 200;
var GALLERY_SAFE_INT = 9007199254740991;
var GALLERY_EXECUTED_MEMORY = 200;
var GALLERY_REQUEST_BUDGET_MS = 5000;

(function () {
    "use strict";

    function safeLog(msg) {
        try {
            log(msg);
        } catch (ignored) {}
    }

    function prop(name, fallback) {
        try {
            if (typeof getProperty !== "function") {
                return fallback;
            }
            var value = getProperty(name, false);
            if (value === null || value === undefined) {
                return fallback;
            }
            var text = String(value);
            return text ? text : fallback;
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

    function readCount(name, fallback) {
        var parsed = parseInt(String(prop(name, "")), 10);
        return isFinite(parsed) && parsed >= 0 ? parsed : fallback;
    }

    function str(value) {
        return value === null || value === undefined ? "" : String(value);
    }

    function numberOrZero(value) {
        var n = Number(value);
        return isFinite(n) && n >= 0 ? n : 0;
    }

    function cmdRes(id, ok, detail) {
        return {command_id: id, ok: ok, detail: detail};
    }

    function identity() {
        var device = "jd-local";
        var session = str(prop("gallery_bridge_session_id", ""));
        if (!session) {
            session = device + "-" + Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 6);
            setProp("gallery_bridge_session_id", session);
        }
        return {device: device, session: String(session)};
    }

    // Reject Java longs above 2^53 that JS already rounded.
    function safeId(value) {
        if (value === null || value === undefined) {
            return null;
        }
        if (typeof value === "number") {
            return isFinite(value) && Math.abs(value) <= GALLERY_SAFE_INT ? String(value) : null;
        }
        var text = String(value);
        if (text === "") {
            return null;
        }
        if (/^-?[0-9]+$/.test(text)) {
            var parsed = Number(text);
            if (!isFinite(parsed) || Math.abs(parsed) > GALLERY_SAFE_INT) {
                return null;
            }
        }
        return text;
    }

    // Read-only check of JD's global linkgrabber auto-start; null means unreadable (never treated as off).
    function globalAutoStart() {
        try {
            var raw = callAPI("config", "get",
                "org.jdownloader.gui.views.linkgrabber.addlinksdialog.LinkgrabberSettings",
                null, "LinkgrabberAutoStartEnabled");
            if (raw === true || raw === false) {
                return raw;
            }
            if (raw === null || raw === undefined || raw === "") {
                return null;
            }
            var text = String(raw).toLowerCase();
            return text === "true" ? true : (text === "false" ? false : null);
        } catch (error) {
            return null;
        }
    }

    function copy(target, source) {
        for (var key in source) {
            if (Object.prototype.hasOwnProperty.call(source, key)) {
                target[key] = source[key];
            }
        }
        return target;
    }

    function loadState() {
        var raw = String(prop("gallery_bridge_executed", ""));
        var failed = {};
        try {
            var parsedFailures = JSON.parse(String(prop("gallery_bridge_failed", "{}")));
            if (parsedFailures && typeof parsedFailures === "object") {
                failed = parsedFailures;
            }
        } catch (ignored) {}
        return {
            seq: readCount("gallery_bridge_seq", 0),
            handshaked: String(prop("gallery_bridge_handshaked", "")) === "1",
            executed: raw ? raw.split(",") : [],
            failed: failed
        };
    }

    function saveState(state) {
        setProp("gallery_bridge_seq", String(state.seq));
        setProp("gallery_bridge_handshaked", state.handshaked ? "1" : "0");
        var failures = state.failed || {};
        var kept = {};
        var executed = state.executed.slice(-GALLERY_EXECUTED_MEMORY);
        for (var i = 0; i < executed.length; i++) {
            if (failures[executed[i]]) {
                kept[executed[i]] = failures[executed[i]];
            }
        }
        setProp("gallery_bridge_executed", executed.join(","));
        try {
            setProp("gallery_bridge_failed", JSON.stringify(kept));
        } catch (ignored) {}
    }

    function linkQuery(base, pageIndex) {
        return copy({
            maxResults: GALLERY_PAGE_SIZE,
            startAt: pageIndex * GALLERY_PAGE_SIZE,
            bytesLoaded: true,
            bytesTotal: true,
            comment: true,
            enabled: true,
            eta: true,
            extractionStatus: true,
            finished: true,
            name: true,
            priority: true,
            running: true,
            saveTo: true,
            skipped: true,
            speed: true,
            status: true,
            url: true
        }, base);
    }

    function paged(namespace, method, base, maxPages, maxRecords) {
        var collected = [];
        for (var page = 0; page < maxPages; page++) {
            var chunk = callAPI(namespace, method, linkQuery(base, page));
            if (!chunk || !chunk.length) {
                break;
            }
            for (var i = 0; i < chunk.length; i++) {
                collected.push(chunk[i]);
                if (collected.length >= maxRecords) {
                    return collected;
                }
            }
            if (chunk.length < GALLERY_PAGE_SIZE) {
                break;
            }
        }
        return collected;
    }

    function queryPkgLinks(namespace, pkgUuids) {
        return paged(namespace, "queryLinks", {packageUUIDs: pkgUuids},
            GALLERY_MAX_PAGES, GALLERY_PAGE_SIZE * GALLERY_MAX_PAGES);
    }

    function galleryPackages() {
        var found = [];
        try {
            var packages = paged("downloadsV2", "queryPackages",
                {childCount: true, saveTo: true}, 20, 2000);
            for (var i = 0; i < packages.length; i++) {
                var entry = packages[i];
                var name = str(entry.name);
                if (name.indexOf(GALLERY_PACKAGE_PREFIX) !== 0) {
                    continue;
                }
                var uuid = safeId(entry.uuid);
                if (uuid !== null) {
                    found.push({
                        uuid: uuid,
                        taskId: name.slice(GALLERY_PACKAGE_PREFIX.length),
                        saveTo: str(entry.saveTo)
                    });
                }
            }
        } catch (ignored) {}
        return found;
    }

    function recordOf(link) {
        var linkId = safeId(link.uuid);
        // Use JD's DownloadLink sandbox so plugin-selected filenames and final paths are exact.
        var sandbox = linkId === null ? null : getDownloadLinkByUUID(linkId);
        return {
            link_id: linkId === null ? "" : linkId,
            name: str(link.name),
            status: sandbox ? str(sandbox.getFinalLinkStatus()) : str(link.status),
            finished: sandbox ? sandbox.isFinished() === true : false,
            running: sandbox ? sandbox.isRunning() === true : link.running === true,
            skipped: sandbox ? sandbox.isSkipped() === true : link.skipped === true,
            extraction_status: sandbox ? str(sandbox.getExtractionStatus()) : "",
            download_path: sandbox ? str(sandbox.getDownloadPath()) : "",
            bytes_loaded: numberOrZero(link.bytesLoaded),
            bytes_total: numberOrZero(link.bytesTotal),
            bytes_total_verified: sandbox ? numberOrZero(sandbox.getBytesTotalVerified()) : 0,
            unsafe_id: linkId === null
        };
    }

    // Detect cloud-folder crawler synthetic OFFLINE zero-byte placeholders without matching real files.
    function isEmptyFolderPlaceholder(record) {
        if (!record || record.finished || record.running || record.unsafe_id || !record.link_id) {
            return false;
        }
        if (record.bytes_loaded !== 0 || record.bytes_total !== 0 || record.bytes_total_verified !== 0) {
            return false;
        }
        if (str(record.status).toUpperCase().indexOf("OFFLINE") < 0) {
            return false;
        }
        var name = str(record.name).trim();
        if (!name && record.download_path) {
            var parts = str(record.download_path).split(/[\/\\]/);
            name = parts.length ? str(parts[parts.length - 1]).trim() : "";
        }
        return name.indexOf("空文件夹!") === 0
            || name.indexOf("空文件夹！") === 0
            || name.indexOf("空資料夾!") === 0
            || name.indexOf("空資料夾！") === 0
            || name.toLowerCase().indexOf("empty folder!") === 0;
    }

    function pagesOf(pkg) {
        var links = queryPkgLinks("downloadsV2", pkg.uuids || [pkg.uuid]);
        var records = [];
        var identity = [];
        var realCount = 0;
        var terminal = true;
        for (var i = 0; i < links.length; i++) {
            var record = recordOf(links[i]);
            records.push(record);
            identity.push(record.link_id);
            if (isEmptyFolderPlaceholder(record)) {
                continue;
            }
            realCount++;
            if (!record.finished || record.skipped) {
                terminal = false;
            }
        }
        if (realCount === 0) {
            terminal = false;
        }
        var totalPages = Math.max(1, Math.ceil(records.length / GALLERY_PAGE_SIZE));
        var pages = [];
        for (var page = 0; page < totalPages; page++) {
            pages.push({
                job_id: pkg.taskId,
                manifest_version: 0,
                snapshot_id: pkg.uuid,
                page_index: page,
                total_count: records.length,
                complete: terminal && page === totalPages - 1,
                expected: page === 0 ? identity : [],
                records: records.slice(page * GALLERY_PAGE_SIZE, (page + 1) * GALLERY_PAGE_SIZE)
            });
        }
        return pages;
    }

    function collectPages() {
        var packages = galleryPackages();
        var grouped = [], byTask = {};
        for (var p = 0; p < packages.length; p++) {
            var entry = packages[p];
            var key = "task:" + entry.taskId;
            if (!byTask[key]) {
                byTask[key] = {taskId: entry.taskId, uuids: [], uuid: ""};
                grouped.push(byTask[key]);
            }
            byTask[key].uuids.push(entry.uuid);
        }
        var out = [];
        for (var i = 0; i < grouped.length; i++) {
            var pkg = grouped[i];
            pkg.uuid = pkg.uuids.slice().sort().join("+");
            var pages = pagesOf(pkg);
            var cursorName = "gallery_bridge_cursor_" + pkg.taskId;
            var start = readCount(cursorName, 0);
            if (start >= pages.length) {
                start = 0;
            }
            var sent = 0;
            while (sent < GALLERY_PAGES_PER_TICK && start + sent < pages.length) {
                out.push(pages[start + sent]);
                sent++;
            }
            var next = start + sent;
            setProp(cursorName, String(next >= pages.length ? 0 : next));
        }
        return out;
    }

    // Persist and verify autoExtract=false in ArchiveSettings before moving or starting owned links.
    function disableArchiveExtraction(linkIds) {
        if (!linkIds.length) {
            return false;
        }
        try {
            var archives = callAPI("extraction", "getArchiveInfo", linkIds, []);
            if (!Array.isArray(archives)) {
                return false;
            }
            var ids = [];
            for (var i = 0; i < archives.length; i++) {
                var id = str(archives[i] && archives[i].archiveId);
                if (!id) {
                    return false;
                }
                if (ids.indexOf(id) < 0) {
                    ids.push(id);
                }
            }
            for (var j = 0; j < ids.length; j++) {
                if (callAPI("extraction", "setArchiveSettings", ids[j], {autoExtract: false}) !== true) {
                    return false;
                }
            }
            if (!ids.length) {
                return true;
            }
            var settings = callAPI("extraction", "getArchiveSettings", ids);
            if (!Array.isArray(settings) || settings.length !== ids.length) {
                return false;
            }
            for (var k = 0; k < ids.length; k++) {
                var verified = false;
                for (var n = 0; n < settings.length; n++) {
                    if (str(settings[n].archiveId) === ids[k] && settings[n].autoExtract === false) {
                        verified = true;
                    }
                }
                if (!verified) {
                    return false;
                }
            }
            return true;
        } catch (e) {
            return false;
        }
    }

    function advanceTasks(tasks) {
        if (!tasks || !tasks.length || globalAutoStart() !== false) {
            return;
        }
        var collecting = callAPI("linkgrabberv2", "isCollecting");
        var collector = collecting === false ? paged("linkgrabberv2", "queryPackages",
            {name: true, childCount: true}, 20, 2000) : [];
        var downloads = galleryPackages();
        for (var i = 0; i < tasks.length; i++) {
            var task = tasks[i];
            if (!task.start) {
                continue;
            }
            var name = GALLERY_PACKAGE_PREFIX + str(task.task_id);
            var moveIds = [], moveValid = true;
            for (var j = 0; j < collector.length; j++) {
                var pkg = collector[j];
                var id = safeId(pkg.uuid);
                if (str(pkg.name) !== name || id === null || !pkg.childCount) {
                    continue;
                }
                var links = queryPkgLinks("linkgrabberv2", [id]);
                if (!links.length || links.length !== Number(pkg.childCount)) {
                    moveValid = false;
                    continue;
                }
                var ids = [], valid = true;
                for (var k = 0; k < links.length; k++) {
                    var lid = safeId(links[k].uuid);
                    if (lid === null) {
                        valid = false;
                        break;
                    }
                    ids.push(lid);
                }
                if (!valid) {
                    moveValid = false;
                    continue;
                }
                moveIds = moveIds.concat(ids);
            }
            if (moveValid && moveIds.length) {
                var stableKey = "gallery_bridge_collect_" + task.task_id;
                var signature = moveIds.slice().sort().join(",");
                if (str(prop(stableKey, "")) === signature) {
                    if (disableArchiveExtraction(moveIds)) {
                        callAPI("linkgrabberv2", "moveToDownloadlist", moveIds, []);
                    }
                } else {
                    setProp(stableKey, signature);
                }
            }
            for (var d = 0; d < downloads.length; d++) {
                var download = downloads[d];
                if (download.taskId !== str(task.task_id)) {
                    continue;
                }
                var startedKey = "gallery_bridge_started_" + task.task_id + "_" + download.uuid;
                if (str(prop(startedKey, "")) === "1") {
                    continue;
                }
                var pending = queryPkgLinks("downloadsV2", [download.uuid]);
                var startIds = [];
                for (var n = 0; n < pending.length; n++) {
                    var nextId = safeId(pending[n].uuid);
                    if (nextId !== null && pending[n].enabled !== false
                        && !pending[n].finished && !pending[n].skipped) {
                        startIds.push(nextId);
                    }
                }
                if (startIds.length) {
                    if (!disableArchiveExtraction(startIds)) {
                        continue;
                    }
                    callAPI("downloadsV2", "forceDownload", startIds, []);
                }
                setProp(startedKey, "1");
            }
        }
    }

    function collectOwnedLinkIds(namespace, pkgUuids) {
        var owned = [];
        for (var p = 0; p < pkgUuids.length; p++) {
            var members = queryPkgLinks(namespace, [pkgUuids[p]]);
            for (var m = 0; m < members.length; m++) {
                var memberId = safeId(members[m].uuid);
                if (memberId !== null) {
                    owned.push(memberId);
                }
            }
        }
        return owned;
    }

    function execute(command) {
        var cid = command.command_id;
        var params = command.params || {};
        if (command.action === "add_links") {
            if (!str(params.links).trim()) {
                return cmdRes(cid, false, "missing share links");
            }
            var query = {
                links: str(params.links),
                packageName: GALLERY_PACKAGE_PREFIX + str(command.job_id),
                assignJobID: true,
                autostart: false,
                autoExtract: false,
                deepDecrypt: false,
                overwritePackagizerRules: true
            };
            if (str(params.destinationFolder)) {
                query.destinationFolder = str(params.destinationFolder);
            }
            if (str(params.packagePassword)) {
                query.packagePassword = str(params.packagePassword);
            }
            var job = callAPI("linkgrabberv2", "addLinks", query);
            var jobId = job === null || job === undefined ? null : safeId(job.id);
            return cmdRes(cid, jobId !== null,
                jobId === null ? "JD did not return a collecting job id" : String(jobId));
        }
        if (["pause", "resume", "remove"].indexOf(command.action) < 0) {
            return cmdRes(cid, false, "unsupported action " + str(command.action));
        }
        var linkIds = [];
        var raw = params.link_ids || [];
        for (var i = 0; i < raw.length; i++) {
            var id = safeId(raw[i]);
            if (id === null) {
                return cmdRes(cid, false, "an id in this command exceeds the safe integer range");
            }
            linkIds.push(id);
        }
        var dlPkgIds = [];
        var packages = galleryPackages();
        for (var p = 0; p < packages.length; p++) {
            if (packages[p].taskId === str(command.job_id)) {
                dlPkgIds.push(packages[p].uuid);
            }
        }
        var owned = collectOwnedLinkIds("downloadsV2", dlPkgIds);
        if (command.action === "remove") {
            var collectorPackageIds = [];
            var collectorPackages = paged("linkgrabberv2", "queryPackages",
                {name: true, childCount: true}, 20, 2000);
            var targetPkgName = GALLERY_PACKAGE_PREFIX + str(command.job_id);
            for (var cp = 0; cp < collectorPackages.length; cp++) {
                var cEntry = collectorPackages[cp];
                var cPkgUuid = str(cEntry.name) === targetPkgName ? safeId(cEntry.uuid) : null;
                if (cPkgUuid !== null) {
                    collectorPackageIds.push(cPkgUuid);
                }
            }
            var collectorOwned = collectOwnedLinkIds("linkgrabberv2", collectorPackageIds);
            var dlRemoveIds = [], lgRemoveIds = [], lgRemovePkgIds = [];
            if (linkIds.length) {
                for (var rq = 0; rq < linkIds.length; rq++) {
                    var targetId = linkIds[rq];
                    var inDownloads = owned.indexOf(targetId) >= 0;
                    var inCollector = collectorOwned.indexOf(targetId) >= 0;
                    if (!inDownloads && !inCollector) {
                        return cmdRes(cid, false, "link does not belong to this task");
                    }
                    if (inDownloads) {
                        dlRemoveIds.push(targetId);
                    }
                    if (inCollector) {
                        lgRemoveIds.push(targetId);
                    }
                }
            } else {
                dlRemoveIds = owned;
                lgRemoveIds = collectorOwned;
                lgRemovePkgIds = collectorPackageIds;
            }
            if (!dlRemoveIds.length && !lgRemoveIds.length && !lgRemovePkgIds.length) {
                return cmdRes(cid, true, "already absent");
            }
            if (dlRemoveIds.length) {
                callAPI("downloadsV2", "removeLinks", dlRemoveIds, []);
            }
            if (lgRemoveIds.length || lgRemovePkgIds.length) {
                callAPI("linkgrabberv2", "removeLinks", lgRemoveIds, lgRemovePkgIds);
            }
            return cmdRes(cid, true, "");
        }
        if (!linkIds.length) {
            linkIds = owned;
        }
        for (var q = 0; q < linkIds.length; q++) {
            if (owned.indexOf(linkIds[q]) < 0) {
                return cmdRes(cid, false, "link does not belong to this task");
            }
        }
        if (!linkIds.length) {
            return cmdRes(cid, false, "task has no download links");
        }
        if (command.action === "pause") {
            callAPI("downloadsV2", "setEnabled", false, linkIds, []);
        } else {
            if (!disableArchiveExtraction(linkIds)) {
                return cmdRes(cid, false, "archive auto-extraction could not be disabled");
            }
            callAPI("downloadsV2", "setEnabled", true, linkIds, []);
            callAPI("downloadsV2", "forceDownload", linkIds, []);
        }
        return cmdRes(cid, true, "");
    }

    function runCommands(state, commands) {
        var results = [];
        if (!commands) {
            return results;
        }
        for (var i = 0; i < commands.length; i++) {
            var command = commands[i];
            var key = str(command.command_id);
            if (!key) {
                continue;
            }
            if (state.executed.indexOf(key) >= 0) {
                // Re-report prior failures rather than answering "duplicate ok".
                var priorFailure = state.failed ? state.failed[key] : null;
                results.push(priorFailure ? cmdRes(key, false, priorFailure) : cmdRes(key, true, "duplicate"));
                continue;
            }
            state.executed.push(key);
            var result;
            try {
                result = execute(command);
            } catch (e) {
                result = cmdRes(key, false, String(e));
            }
            if (!result) {
                result = cmdRes(key, false, "no result");
            }
            if (!state.failed) {
                state.failed = {};
            }
            if (result.ok === false) {
                state.failed[key] = str(result.detail);
            } else {
                delete state.failed[key];
            }
            results.push(result);
        }
        return results;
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

    function requestBudget() {
        if (str(prop("gallery_bridge_java_http_blocked", "")) === "1") {
            return 0;
        }
        return hasJavaHttp() ? GALLERY_REQUEST_BUDGET_MS : 0;
    }

    function coerceResponseText(raw) {
        if (raw === null || raw === undefined || (typeof raw !== "string" && typeof raw !== "object")) {
            return null;
        }
        var text = String(raw);
        return text ? text : null;
    }

    function readAll(reader, deadline) {
        var chunks = [];
        var line = reader.readLine();
        while (line !== null) {
            if (new Date().getTime() > deadline) {
                throw "request budget exhausted";
            }
            chunks.push(String(line));
            line = reader.readLine();
        }
        return chunks.join("\n");
    }

    function javaPost(body, budget) {
        var deadline = new Date().getTime() + budget;
        var conn = null;
        var reachedNetwork = false;
        try {
            conn = new java.net.URL(GALLERY_URL).openConnection();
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
            var stream = code >= 400 ? conn.getErrorStream() : conn.getInputStream();
            if (stream === null) {
                return {fallback: false, body: ""};
            }
            try {
                return {
                    fallback: false,
                    body: readAll(new java.io.BufferedReader(new java.io.InputStreamReader(stream, "UTF-8")), deadline)
                };
            } finally {
                try { stream.close(); } catch (ignored) {}
            }
        } catch (e) {
            if (e !== "request budget exhausted"
                && (!reachedNetwork || isJavaSandboxError(e))
                && typeof postPage === "function") {
                return {fallback: true, body: null};
            }
            safeLog("Gallery bridge: request failed or exceeded the " + budget + " ms budget");
            return {fallback: false, body: null};
        } finally {
            if (conn !== null) {
                try { conn.disconnect(); } catch (ignored) {}
            }
        }
    }

    function postViaPostPage(body) {
        return typeof postPage === "function" ? coerceResponseText(postPage(GALLERY_URL, body)) : null;
    }

    // Fall back to plain postPage and remember the sandbox block if Rhino denies Java HTTP.
    function exchangePost(body) {
        var fallbackBodyFn = arguments.length > 1 ? arguments[1] : null;
        var budget = requestBudget();
        if (budget > 0) {
            var viaJava = javaPost(body, budget);
            if (!viaJava.fallback) {
                return coerceResponseText(viaJava.body);
            }
            setProp("gallery_bridge_java_http_blocked", "1");
            return postViaPostPage(typeof fallbackBodyFn === "function" ? fallbackBodyFn() : body);
        }
        return postViaPostPage(body);
    }

    function buildExchangeBody(payload) {
        return "token=" + encodeURIComponent(GALLERY_TOKEN) +
            "&payload=" + encodeURIComponent(JSON.stringify(payload));
    }

    function postPayload(payload) {
        return exchangePost(buildExchangeBody(payload), function () {
            payload.capabilities.request_timeout_ms = 0;
            return buildExchangeBody(payload);
        });
    }

    function exchange(identityInfo) {
        var state = loadState();
        state.seq = state.seq + 1;
        var payload = {
            version: GALLERY_PROTOCOL,
            bridge_id: identityInfo.device,
            session_id: str(identityInfo.session),
            seq: state.seq,
            ack: state.seq > 1 ? state.seq - 1 : 0,
            command_acks: [],
            command_results: [],
            pages: [],
            capabilities: {
                script_version: GALLERY_SCRIPT_VERSION,
                protocol_version: GALLERY_PROTOCOL,
                supports_commands: true,
                supports_pagination: true,
                supports_download_path: true,
                supports_snapshot: true,
                max_page_size: GALLERY_PAGE_SIZE,
                request_timeout_ms: requestBudget(),
                linkgrabber_auto_start_enabled: globalAutoStart()
            }
        };
        payload.pages = collectPages();

        var response = postPayload(payload);
        if (!response) {
            safeLog("Gallery bridge: postPage returned empty response");
            saveState(state);
            return;
        }
        var parsed = JSON.parse(response);
        if (!parsed || parsed.ok !== true) {
            safeLog("Gallery bridge: exchange was rejected; check connection and pairing");
            saveState(state);
            return;
        }
        if (parsed.script_revision) {
            setProp("gallery_bridge_server_revision", str(parsed.script_revision));
        }
        state.handshaked = true;
        var results = runCommands(state, parsed.commands);
        if (results.length) {
            for (var i = 0; i < results.length; i++) {
                payload.command_acks.push(results[i].command_id);
            }
            payload.command_results = results;
            payload.pages = [];
            state.seq = state.seq + 1;
            payload.seq = state.seq;
            payload.ack = state.seq - 1;
            payload.capabilities.request_timeout_ms = requestBudget();
            postPayload(payload);
        }
        saveState(state);
        advanceTasks(parsed.tasks);
    }

    try {
        exchange(identity());
    } catch (e) {
        // Never log raw JD exception text: it can contain the request body and pairing key.
        safeLog("Gallery bridge: exchange failed; check connection, pairing and script permissions");
    }
})();
