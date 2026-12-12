// Count request dispositions and actual worker exits, including subwindows and retired domains.
var ceeSolveAudit;
(function () {
    var bus = Java.loadClass('net.neoforged.neoforge.common.NeoForge').EVENT_BUS;
    var owner = typeof ceeAuditId === 'undefined' ? null : ceeAuditId;
    if (ceeSolveAudit && (ceeSolveAudit.owner || null) !== owner) throw new Error('Solve audit belongs to another run');
    if (ceeSceneAction === 'observe' && ceeSolveAudit) return JSON.stringify(ceeSolveAudit.report);
    if (ceeSceneAction === 'drain' && ceeSolveAudit) {
        ceeSolveAudit.draining = true;
        return JSON.stringify(ceeSolveAudit.report);
    }
    if (ceeSceneAction === 'stop') {
        if (!ceeSolveAudit) return JSON.stringify(null);
        bus.unregister(ceeSolveAudit.listener);
        bus.unregister(ceeSolveAudit.preListener);
        var report = ceeSolveAudit.report;
        ceeSolveAudit = null;
        return JSON.stringify(report);
    }
    if (ceeSceneAction !== 'start' || ceeSolveAudit) throw new Error('Expected a fresh solve audit');
    var level = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
    var data = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
    var report = {ticks:0, missingReports:0, samplingErrors:0, observedRequests:0, over20ms:0, peak:null, multiDomainTicks:0,
        delivered:0, discarded:0, failed:0, timeouts:0, timeoutExits:0, pendingTimeouts:0, isolated:0, backoff:0, skipReasons:{}, byDomain:{},
        waitMs:0, peakWaitMs:0, peakCancellationMs:0, deliveryOver20ms:0, peakCaptureToDeliveryMs:0, deliveredOver20ms:0, peakDeliveredMs:0,
        peakCaptureMs:0, peakDomainQueueMs:0, peakDomainNativeMs:0, peakDomainDeliveryMs:0};
    // Pair the longest Post-to-Post interval with the electrical timings from that tick.
    // The gap before Pre includes idle time and work outside these event hooks.
    var clock = Java.loadClass('java.lang.System');
    var priority = Java.loadClass('net.neoforged.bus.api.EventPriority');
    var consumer = Java.loadClass('java.util.function.Consumer');
    var previousPost = null, preStart = null;
    var preListener = new consumer({accept:function () { preStart = Number(clock.nanoTime()); }});
    var previousTick = null;
    var pending = {};
    var listener = new (Java.loadClass('java.util.function.Consumer'))({accept:function () {
        var draining = ceeSolveAudit.draining;
        var post = Number(clock.nanoTime()), priorPost = previousPost;
        previousPost = post;
        if (!draining) report.ticks++;
        try {
            var progress = data.ticker.electromagnetism$nativeProgress();
            if (!progress.isPresent()) { report.missingReports++; return; }
            var current = progress.get();
            if (current.auditTick() === previousTick) return;
            previousTick = current.auditTick();
            var domains = {};
            if (!draining) {
                var wall = current.captureToDeliveryNanos()/1e6;
                report.peakCaptureToDeliveryMs = Math.max(report.peakCaptureToDeliveryMs, wall);
                if (wall > 20) report.deliveryOver20ms++;
                var wait = current.waitNanos()/1e6;
                if (priorPost !== null && preStart !== null && preStart >= priorPost) {
                    var interval = (post - priorPost) / 1e6;
                    if (!report.longestInterval || interval > report.longestInterval.intervalMs) {
                        report.longestInterval = {tick:Number(current.auditTick()), intervalMs:interval,
                            beforePreMs:(preStart-priorPost)/1e6, preToPostMs:(post-preStart)/1e6,
                            captureToDeliveryMs:wall, captureMs:current.captureNanos()/1e6, waitMs:wait};
                    }
                }
                report.waitMs += wait;
                report.peakWaitMs = Math.max(report.peakWaitMs, wait);
                report.peakCaptureMs = Math.max(report.peakCaptureMs, current.captureNanos()/1e6);
                current.domains().forEach(function (domain) {
                    if (domain.tick() !== current.tick()) return;
                    report.peakDomainQueueMs = Math.max(report.peakDomainQueueMs, domain.queueNanos()/1e6);
                    report.peakDomainNativeMs = Math.max(report.peakDomainNativeMs, domain.nativeNanos()/1e6);
                    report.peakDomainDeliveryMs = Math.max(report.peakDomainDeliveryMs, domain.deliveryNanos()/1e6);
                });
            }
            current.requests().forEach(function (event) {
                var outcome = String(event.outcome()), id = String(event.domain());
                if (draining && outcome !== 'timeoutExit') return;
                var counts = report.byDomain[id] || (report.byDomain[id] = {});
                counts[outcome] = (counts[outcome] || 0) + 1;
                switch (outcome) {
                    case 'delivered':
                        var latency = event.captureToDeliveryNanos()/1e6;
                        report.delivered++;
                        report.peakDeliveredMs = Math.max(report.peakDeliveredMs, latency);
                        if (latency > 20) report.deliveredOver20ms++;
                        return;
                    case 'discarded': report.discarded++; return;
                    case 'timeout':
                        pending[id] = true;
                        report.timeouts++;
                        report.pendingTimeouts++;
                        return;
                    case 'failed': report.failed++; break;
                    case 'timeoutExit':
                        // A worker submitted before this sampling window may finish inside it.
                        if (!pending[id]) return;
                        delete pending[id];
                        report.pendingTimeouts--;
                        report.timeoutExits++;
                        report.peakCancellationMs = Math.max(report.peakCancellationMs, event.cancellationNanos()/1e6);
                        break;
                    case 'isolated':
                    case 'backoff':
                        report[outcome]++;
                        var reason = String(event.reason());
                        report.skipReasons[reason] = (report.skipReasons[reason] || 0) + 1;
                        return;
                }
                if (event.solveNanos() < 0) return;
                var ms = event.solveNanos()/1e6;
                domains[id] = true;
                report.observedRequests++;
                if (ms > 20) report.over20ms++;
                if (!report.peak || ms > report.peak.ms)
                    report.peak = {ms:ms, session:id, tick:current.tick(), outcome:outcome};
            });
            if (!draining && Object.keys(domains).length > 1) report.multiDomainTicks++;
        } catch (e) { report.samplingErrors++; report.lastError = String(e); }
    }});
    bus.addListener(priority.HIGHEST, Java.loadClass('net.neoforged.neoforge.event.tick.ServerTickEvent$Pre'), preListener);
    bus.addListener(priority.LOWEST,
        Java.loadClass('net.neoforged.neoforge.event.tick.ServerTickEvent$Post'), listener);
    ceeSolveAudit = {listener:listener, preListener:preListener, report:report, owner:owner, draining:false};
    return JSON.stringify({started:true});
})();
