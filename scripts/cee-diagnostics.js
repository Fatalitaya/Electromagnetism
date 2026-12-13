var ceeMotorTiming;
var ceeSolveAudit;
(function () {
    // Run start after the load is connected. Observe returns complete 120 s windows
    // after 30 s of warm-up. Stop removes the listener. Times are milliseconds.
    function timingScene() {
        function type(name) { return Java.loadClass(name); }
        var bus=type('net.neoforged.neoforge.common.NeoForge').EVENT_BUS;
        var priority=type('net.neoforged.bus.api.EventPriority');
        var clock=type('java.lang.System'), Consumer=type('java.util.function.Consumer');
        if (ceeSceneAction==='start') {
            if (typeof ceeMotorTiming!=='undefined' && ceeMotorTiming.active) throw new Error('Timing already active');
            var state={active:true,origin:Number(clock.nanoTime())/1e6,last:0,windows:[]};
            var server=type('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer(),level=server.overworld();
            var data=type('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
            var spark=type('me.lucko.spark.api.SparkProvider').get().tps();
            var fiveSeconds=type('me.lucko.spark.api.statistic.StatisticWindow$TicksPerSecond').SECONDS_5;
            state.listener=new Consumer({accept:function() {
                var now=Number(clock.nanoTime())/1e6,elapsed=now-state.origin-30000;
                var n=Math.floor(elapsed/120000), interval=now-state.last;
                state.last=now;
                // The previous virtual tickServer call has returned. The current Post event
                // still runs inside tickServer, so its duration becomes available next tick.
                var previous=state.previous;
                if (previous && typeof server.electromagnetism$lastServerTickNanos==='function') {
                    var ms=Number(server.electromagnetism$lastServerTickNanos())/1e6;
                    previous.active.push(ms);
                    if (!previous.slowestActiveTick || ms>previous.slowestActiveTick.ms)
                        previous.slowestActiveTick={tick:previous.lastTick,ms:ms};
                }
                state.previous=null;
                if (n<0 || n>=3) return;
                var w=state.windows[n];
                if (!w) w=state.windows[n]={first:now,firstTick:Number(level.getGameTime()),intervals:[],active:[],delivery:[],sparkTps:[],maxDomain:0,rejections:0};
                var report=data.ticker.electromagnetism$nativeProgress();
                w.last=now; w.lastTick=Number(level.getGameTime());
                state.previous=w;
                if (w.lastTick%20===0) w.sparkTps.push(Number(spark.poll(fiveSeconds)));
                w.intervals.push(interval);
                if (report.isPresent()) {
                    var r=report.get();
                    var total=Number(r.captureToDeliveryNanos())/1e6;
                    w.delivery.push(total);
                    if (!w.slowestDelivery || total>w.slowestDelivery.elapsedMs) {
                        var domains=[];
                        r.domains().forEach(function(d) {
                            domains.push({session:String(d.session()),queueMs:Number(d.queueNanos())/1e6,
                                nativeMs:Number(d.nativeNanos())/1e6,waitMs:Number(d.waitNanos())/1e6,
                                deliveryMs:Number(d.deliveryNanos())/1e6});
                        });
                        w.slowestDelivery={tick:Number(r.tick()),elapsedMs:total,captureMs:Number(r.captureNanos())/1e6,domains:domains};
                    }
                    r.domains().forEach(function(d) {
                        var ms=Number(d.lastSolveNanos())/1e6;
                        if (ms>w.maxDomain) { w.maxDomain=ms; w.slowest=String(d.session()); }
                        if (String(d.diagnostic().status())==='REJECTED') w.rejections++;
                    });
                }
            }});
            bus.addListener(priority.LOWEST,type('net.neoforged.neoforge.event.tick.ServerTickEvent$Post'),state.listener);
            ceeMotorTiming=state;
        }
        if (typeof ceeMotorTiming==='undefined') throw new Error('Start timing first');
        if (ceeSceneAction==='stop' && ceeMotorTiming.active) {
            bus.unregister(ceeMotorTiming.listener);
            ceeMotorTiming.active=false;
        }
        function stats(list) {
            if (!list || !list.length) return null;
            var a=list.slice().sort(function(x,y){return x-y;});
            return {p95:a[Math.ceil(a.length*.95)-1],p99:a[Math.ceil(a.length*.99)-1],max:a[a.length-1]};
        }
        var elapsed=Number(clock.nanoTime())/1e6-ceeMotorTiming.origin;
        return JSON.stringify({elapsed:elapsed, windows:ceeMotorTiming.windows.map(function(w,i) {
            return {complete:elapsed>=30000+120000*(i+1),firstTick:w.firstTick,lastTick:w.lastTick,ticks:w.lastTick-w.firstTick,
                tps:1000*(w.lastTick-w.firstTick)/(w.last-w.first),tickIntervalMs:stats(w.intervals),
                activeTickMs:stats(w.active),captureToDeliveryMs:stats(w.delivery),slowestDomain:w.slowest,slowestDomainMs:w.maxDomain,
                sparkFiveSecondTps:w.sparkTps && w.sparkTps.length ? {min:Math.min.apply(null,w.sparkTps),
                    mean:w.sparkTps.reduce(function(a,b){return a+b;},0)/w.sparkTps.length} : null,
                slowestActiveTick:w.slowestActiveTick,slowestDelivery:w.slowestDelivery,rejectedDomainSamples:w.rejections};
        })});
    }

    // Count request dispositions and actual worker exits, including subwindows and retired domains.
    function auditScene() {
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
        var report = {ticks:0, missingReports:0, samplingErrors:0, observedRequests:0, over20ms:0, peak:null,
            updates:0, steady:0, steadyOver5ms:0, updatesOver20ms:0, peakUpdateMs:0, peakSteadyMs:0, multiDomainTicks:0,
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
                    var update = event.circuitUpdate();
                    var kind = update ? 'updates' : 'steady';
                    counts[kind] = (counts[kind] || 0) + 1;
                    report[kind]++;
                    var peakKey = update ? 'peakUpdateMs' : 'peakSteadyMs';
                    counts[peakKey] = Math.max(counts[peakKey] || 0, ms);
                    report[peakKey] = Math.max(report[peakKey], ms);
                    if (ms > (update ? 20 : 5)) {
                        var excess = update ? 'updatesOver20ms' : 'steadyOver5ms';
                        report[excess]++;
                        counts[excess] = (counts[excess] || 0) + 1;
                    }
                    if (ms > 20) report.over20ms++;
                    if (!report.peak || ms > report.peak.ms)
                        report.peak = {ms:ms, circuitUpdate:update, session:id, tick:current.tick(), outcome:outcome};
                });
                if (!draining && Object.keys(domains).length > 1) report.multiDomainTicks++;
            } catch (e) { report.samplingErrors++; report.lastError = String(e); }
        }});
        bus.addListener(priority.HIGHEST, Java.loadClass('net.neoforged.neoforge.event.tick.ServerTickEvent$Pre'), preListener);
        bus.addListener(priority.LOWEST,
            Java.loadClass('net.neoforged.neoforge.event.tick.ServerTickEvent$Post'), listener);
        ceeSolveAudit = {listener:listener, preListener:preListener, report:report, owner:owner, draining:false};
        return JSON.stringify({started:true});
    }

    function runtimeScene() {
        var syncServer = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
        var syncData = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(syncServer.overworld());
        var syncProgress = syncData.ticker.electromagnetism$nativeProgress();
        var syncResult = {status: String(syncData.ticker.electromagnetism$nativeStatus()), caughtUp: false,
            playerModified: false, domains: [], maxConcurrentSolves: 0, totalSolveMs: 0, slowestSolveMs: 0};
        if (syncProgress.isPresent()) {
            var metrics = Java.loadClass('com.electromagnetism.integration.cee.world.CircuitMetrics').of(syncServer.overworld()).snapshot();
            syncResult.captureAndMechanical = {capturedDevices:Number(metrics.capturedDevices()), fullWireCaptures:Number(metrics.fullWireCaptures()),
                rebuiltWires:Number(metrics.rebuiltWires()), lastTorqueNewtonMetres:Number(metrics.lastTorqueNewtonMetres()),
                rotationUpdates:Number(metrics.rotationUpdates()), capacityUpdates:Number(metrics.capacityUpdates()), stressUpdates:Number(metrics.stressUpdates())};
            var report = syncProgress.get();
            syncResult.captureMs = Number(report.captureNanos()) / 1e6;
            syncResult.captureToDeliveryMs = Number(report.captureToDeliveryNanos()) / 1e6;
            syncResult.tick = Number(report.tick());
            syncResult.caughtUp = String(report.diagnostic().status()) === 'READY';
            var endpoints = [];
            report.domains().forEach(function(domain) {
                var completed = Number(domain.lastCompletedTick()) === syncResult.tick;
                syncResult.caughtUp = syncResult.caughtUp && completed && Number(domain.consecutiveSkips()) === 0;
                var duration = Number(domain.lastSolveNanos()) / 1e6;
                var start = Number(domain.lastSolveStartNanos()) / 1e6;
                syncResult.domains.push({session: String(domain.session()), completed: completed,
                    nativeMs: Number(domain.nativeNanos()) / 1e6, queueMs: Number(domain.queueNanos()) / 1e6, waitMs: Number(domain.waitNanos()) / 1e6,
                    deliveryMs: Number(domain.deliveryNanos()) / 1e6,
                    lastCompletedTick: Number(domain.lastCompletedTick()),
                    completedTicks: Number(domain.completedTicks()), attemptedTicks: Number(domain.attemptedTicks()),
                    consecutiveSkips: Number(domain.consecutiveSkips()),
                    status: String(domain.diagnostic().status()), worker: Number(domain.lastWorkerId()), lastSolveMs: duration});
                if (completed && duration > 0) {
                    endpoints.push([start, 1], [start + duration, -1]);
                    syncResult.totalSolveMs += duration;
                    syncResult.slowestSolveMs = Math.max(syncResult.slowestSolveMs, duration);
                }
            });
            endpoints.sort(function(a, b) { return a[0] - b[0] || a[1] - b[1]; });
            var active = 0;
            endpoints.forEach(function(point) {
                active += point[1];
                syncResult.maxConcurrentSolves = Math.max(syncResult.maxConcurrentSolves, active);
            });
        }
        return JSON.stringify(syncResult);
    }

    switch (ceeScene) {
        case 'timing': return timingScene();
        case 'audit': return auditScene();
        case 'runtime': return runtimeScene();
        default: throw new Error('Unknown scene: ' + ceeScene);
    }
})();
