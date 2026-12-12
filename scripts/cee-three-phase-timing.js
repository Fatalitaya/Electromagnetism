// Run start after the load is connected. Observe returns complete 120 s windows
// after 30 s of warm-up. Stop removes the listener. Times are milliseconds.
var ceeMotorTiming;
(function () {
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
})();
