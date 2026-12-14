var ceeMotorTiming;
var ceeSolveAudit;
var ceeGridWindow;
(function () {
    // Use -Scene mixed-grids -GridCount 64 -Origin -120,-59,8 on a loaded empty site.
    // Observe, setup, observe, connect on a later tick, observe, start, then observe after
    // 100 server ticks. To extend the same site use -ExistingGrids 64 -GridCount 128.
    function mixedGridsScene() {
        function type(name) { return Java.loadClass(name); }
        var action = ceeSceneAction, n = ceeGridCount, first = ceeExistingGrids;
        var origin = typeof ceeSceneOrigin === 'undefined' ? [-120,-59,8] : ceeSceneOrigin;
        var server = type('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
        var level = server.overworld();
        var data = type('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
        var bus = type('net.neoforged.neoforge.common.NeoForge').EVENT_BUS;
        var Pos = type('net.minecraft.core.BlockPos'), Id = type('net.minecraft.resources.ResourceLocation');
        var blocks = type('net.minecraft.core.registries.BuiltInRegistries').BLOCK;
        var battery = blocks.get(Id.parse('electroenergetics:creative_battery'));
        var resistor = blocks.get(Id.parse('electroenergetics:creative_resistor'));
        var floor = blocks.get(Id.parse('minecraft:smooth_stone')).defaultBlockState();
        var Stack = type('net.minecraft.world.item.ItemStack');
        var Scroll = type('com.simibubi.create.foundation.blockEntity.behaviour.scrollValue.ScrollValueBehaviour');
        var Node = type('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
        var Wire = type('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
        var Types = type('com.george_vi.electroenergetics.CEEWireTypes');
        var ids = type('com.electromagnetism.integration.cee.BranchIds');
        var progress = data.ticker.electromagnetism$nativeProgress();
        var result = {tick:Number(level.getGameTime()), grids:n, origin:origin, measured:0, sessions:0,
            status:String(data.ticker.electromagnetism$nativeStatus())};
        if (progress.isPresent()) {
            result.domains = progress.get().domains().size();
            result.captureToDeliveryMs = progress.get().captureToDeliveryNanos()/1e6;
        }
        if (action === 'stop') {
            if (ceeGridWindow && ceeGridWindow.report.active) {
                bus.unregister(ceeGridWindow.listener);
                ceeGridWindow.report.active = false;
            }
            return JSON.stringify(result);
        }
        if (['setup','connect','observe','start'].indexOf(action) < 0) throw new Error('Unknown mixed-grid action');
        if (action !== 'observe' && ceeGridWindow && ceeGridWindow.report.active) throw new Error('Sampling in progress');

        function place(pos, block, ac) {
            level.setBlockAndUpdate(pos.below(), floor);
            level.setBlockAndUpdate(pos.south(), floor);
            var state = block.defaultBlockState();
            if (ac) {
                var prop = block.getStateDefinition().getProperty('ac');
                state = state.setValue(prop, prop.getValue('true').get());
            }
            level.setBlockAndUpdate(pos, state);
            block.setPlacedBy(level, pos, state, null, new Stack(block.asItem()));
        }
        function requireEmpty(pos) {
            if (!level.isLoaded(pos) || level.isOutsideBuildHeight(pos) || !level.isEmptyBlock(pos))
                throw new Error('Unavailable grid site ' + pos);
        }
        var rows = [], sessions = {};
        for (var i = 0; i < n; i++) {
            var a = new Pos(origin[0]+(i%8)*9, origin[1], origin[2]+Math.floor(i/8)*4), b = a.east(4);
            if (!level.isLoaded(a) || !level.isLoaded(b)) throw new Error('Unloaded grid ' + i);
            var source = data.deviceSD.getDevice(a), load = data.deviceSD.getDevice(b);
            var matches = source && load && level.getBlockState(a).is(battery) && level.getBlockState(b).is(resistor);
            if (matches) {
                var branch = ids.branchId(load,'main'), domain = data.ticker.electromagnetism$solvingDomain(branch);
                var reading = data.ticker.electromagnetism$reading(branch);
                if (domain.isPresent() && reading.isPresent() &&
                        Math.abs(reading.get().windowEnd()-result.tick*0.05) <= 0.051) {
                    sessions[String(domain.get())] = true;
                    result.measured++;
                }
            }
            if (action === 'observe') continue;
            if (action === 'setup' && i >= first) {
                [a,a.below(),a.south(),b,b.below(),b.south()].forEach(requireEmpty);
            } else if (!matches) throw new Error('Grid fixture mismatch at ' + a);
            if (action === 'start') {
                if (Number(source.voltage) !== (i%4===0?0:12) || Number(source.acFrequency) !== (i%4===2?20:0) ||
                        Number(load.properties.resistance) !== (i%4===3?240:120))
                    throw new Error('Grid settings changed at ' + a);
                for (var k = 0; k < 2; k++) {
                    var from = new Node(k,a), to = new Node(k,b), wires = data.getConnections(from);
                    if (wires.size() !== 1 || data.getConnections(to).size() !== 1)
                        throw new Error('Expected one lead per terminal at ' + a);
                    var wire = wires.iterator().next();
                    if (!(wire.node1().equals(from) ? wire.node2() : wire.node1()).equals(to))
                        throw new Error('Unexpected grid wiring at ' + a);
                }
                continue;
            }
            if (i < first) continue;
            var row = {a:a, b:b, ac:i%4===2, volts:i%4===0?0:12, ohms:i%4===3?240:120, leads:[]};
            if (action === 'connect') {
                for (var pin = 0; pin < 2; pin++) {
                    var p = new Node(pin,a), q = new Node(pin,b);
                    if (!data.hasNode(p) || !data.hasNode(q) || !data.getConnections(p).isEmpty() || !data.getConnections(q).isEmpty())
                        throw new Error('Unavailable or already wired grid terminal ' + p);
                    row.leads.push([p,q]);
                }
            }
            rows.push(row);
        }
        result.sessions = Object.keys(sessions).length;
        // Validate all sites and endpoints before changing any of them.
        if (action === 'setup' || action === 'connect') {
            rows.forEach(function(row) {
                if (action === 'setup') {
                    place(row.a,battery,row.ac);
                    place(row.b,resistor,false);
                    var be = level.getBlockEntity(row.a), device = data.deviceSD.getDevice(row.a);
                    be.getBehaviour(Scroll.TYPE).setValue(row.volts*1000);
                    device.voltage = row.volts;
                    device.acFrequency = row.ac ? 20 : 0;
                    device.phaseOffset = 0;
                    level.getBlockEntity(row.b).setResistance(row.ohms);
                } else row.leads.forEach(function(lead) {
                    data.connect(lead[0],lead[1],Wire.ofLength(Types.STANDARD.get(),5));
                });
            });
            data.deviceSD.setDirty();
            data.setDirty();
            ceeGridWindow = null;
        }
        if (action === 'start') {
            if (result.sessions !== n) throw new Error('Wait for a fresh reading in each independent grid');
            var Consumer = type('java.util.function.Consumer');
            var spark = type('me.lucko.spark.api.SparkProvider').get().tps();
            var five = type('me.lucko.spark.api.statistic.StatisticWindow$TicksPerSecond').SECONDS_5;
            var cpu = type('java.lang.ProcessHandle').current();
            var started = Number(cpu.info().totalCpuDuration().get().toMillis());
            var times = [], window = {active:true, ticks:0, over5ms:0, invalidTicks:0, grids:n, origin:origin};
            var listener = new Consumer({accept:function() {
                if (!window.active) return;
                try {
                    var sample = data.ticker.electromagnetism$nativeProgress().get();
                    var ms = Number(sample.captureToDeliveryNanos())/1e6;
                    times.push(ms);
                    if (ms > 5) window.over5ms++;
                    if (sample.domains().size() !== result.domains || String(sample.diagnostic().status()) !== 'READY')
                        window.invalidTicks++;
                    if (++window.ticks < 100) return;
                    times.sort(function(a,b) { return a-b; });
                    window.p99Ms = times[98];
                    window.meanMs = times.reduce(function(a,b) { return a+b; },0)/100;
                    window.sparkTps5s = Number(spark.poll(five));
                    window.processCpuMs = Number(cpu.info().totalCpuDuration().get().toMillis())-started;
                    window.passed = window.invalidTicks === 0 && window.p99Ms <= 5;
                } catch (e) {
                    window.error = String(e);
                    window.passed = false;
                }
                window.active = false;
                bus.unregister(listener);
            }});
            bus.addListener(type('net.neoforged.bus.api.EventPriority').LOWEST,
                type('net.neoforged.neoforge.event.tick.ServerTickEvent$Post'),listener);
            ceeGridWindow = {listener:listener, report:window};
        }
        if (ceeGridWindow && ceeGridWindow.report.grids === n && ceeGridWindow.report.origin.join(',') === origin.join(','))
            result.window = ceeGridWindow.report;
        return JSON.stringify(result);
    }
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
            peakCaptureMs:0, peakDomainQueueMs:0, peakDomainNativeMs:0, peakDomainDeliveryMs:0,
            attempts:0, continuations:0, queueMs:0, solveMs:0, nativeMs:0, continuationMs:0,
            protectionMs:0, deliveryMs:0};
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
                    // Worker totals overlap across domains. Wall time is measured above.
                    var totals = current.timings();
                    report.attempts += Number(totals.attempts());
                    report.continuations += Number(totals.continuations());
                    report.queueMs += totals.queueNanos()/1e6;
                    report.solveMs += totals.solveNanos()/1e6;
                    report.nativeMs += totals.nativeNanos()/1e6;
                    report.continuationMs += totals.continuationNanos()/1e6;
                    report.protectionMs += totals.protectionNanos()/1e6;
                    report.deliveryMs += totals.deliveryNanos()/1e6;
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
        case 'mixed-grids': return mixedGridsScene();
        case 'timing': return timingScene();
        case 'audit': return auditScene();
        case 'runtime': return runtimeScene();
        default: throw new Error('Unknown scene: ' + ceeScene);
    }
})();
