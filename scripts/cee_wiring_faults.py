"""Loaded AutoJS wiring faults. All endpoints refer to the checked creative fixture layouts."""
import math
import time
from functools import partial


# Each tuple lists the normal wires to lift and the temporary wires to install in the same tick.
# The DC feed resistors remain in series with their sources under fault.
BRIDGE = {
    "positive-bus-split": (["highB.0 highC.0"], []),
    "negative-leg-open": (["lowA.1 lowB.1"], []),
    "secondary-phase-open": (["txA.2 lowA.0"], []),
    "two-primary-phases-open": (["brush.1 txA.1", "brush.2 txB.1"], []),
    "secondary-neutral-open": (["brush.0 txA.3"], []),
    "secondary-line-to-line": ([], ["txA.2 txB.2"]),
    "secondary-line-to-neutral": ([], ["txA.2 brush.0"]),
    "dc-link-short": ([], ["highC.0 lowC.1"]),
    "bridge-diode-bypass": ([], ["txB.2 highB.0"]),
    "reversed-secondary": (["txA.2 lowA.0", "brush.0 txA.3"], ["txA.3 lowA.0", "brush.0 txA.2"]),
    "dc-load-open": (["highC.0 load.0"], []),
    "reversed-dc-load": (["highC.0 load.0", "lowC.1 load.1"], ["highC.0 load.1", "lowC.1 load.0"]),
    "both-load-leads-positive": (["lowC.1 load.1"], ["highB.0 load.1"]),
}
DC = {
    "standby-supply-transfer": (["exciter.0 feed.0"], ["auxFeed.1 load.0"]),
    "diode-load-open": (["diode.0 diodeLoad.0"], []),
    "source-feed-open": (["exciter.0 feed.0"], []),
    "return-open": (["exciter.1 load.1"], []),
    "bus-short": ([], ["feed.1 exciter.1"]),
    "capacitor-discharge-short": ([], ["charge.1 load.1"]),
    "charged-capacitor-isolated": (["charge.1 cap.0", "load.1 cap.1", "cap.1 coil.1"], ["load.1 coil.1"]),
    "inductor-interrupted": (["coilFeed.1 coil.0"], []),
    "freewheeling-inductor": (["coilFeed.1 coil.0"], ["coil.0 cap.1"]),
    "reversed-diode": (["coilFeed.0 diode.1", "diode.0 diodeLoad.0"], ["coilFeed.0 diode.0", "diode.1 diodeLoad.0"]),
    "unequal-parallel-sources": ([], ["auxFeed.1 load.0"]),
    "double-fault": (["exciter.0 feed.0"], ["auxFeed.1 load.0", "charge.1 load.1"]),
    "standby-feed-to-return": ([], ["auxFeed.1 load.1"]),
    "diode-load-on-unrectified-feed": (["diode.0 diodeLoad.0"], ["coilFeed.0 diodeLoad.0"]),
}


def blocked_positive_leg(r):
    # Splitting the positive bus leaves only C feeding the load. At 256 rpm C can
    # be the lowest phase for an entire 50 ms window. The return junction then
    # clamps the load and the only current is highC's reverse leakage.
    leg, load = r["highC"], r["load"]
    off_siemens = 2e-8  # Rectifier::OFF_SIEMENS
    return (all(r["txC"][field] <= min(r["txA"][field], r["txB"][field])
                for field in ("meanV", "endV"))
            and leg["meanV"] < 0 and leg["endV"] < 0
            and math.isclose(leg["rmsA"], off_siemens * leg["rmsV"], rel_tol=.01, abs_tol=1e-12)
            and math.isclose(load["rmsA"], leg["rmsA"], rel_tol=.01, abs_tol=1e-12)
            and load["rmsV"] <= 1e-4 and load["watts"] > 0)


def check_fault(name, r, baseline, fail):
    load = r["load"]
    near_open = 1e-4
    if name in BRIDGE:
        if name == "both-load-leads-positive":
            if load["rmsV"] > .1 or load["rmsA"] > near_open or max(r["tx"+p]["rmsV"] for p in "ABC") < 1:
                fail("same-rail load retained voltage/current or the AC supply was lost")
        elif name == "dc-load-open":
            if load["rmsA"] > 1e-5 or abs(load["watts"]) > 1e-4:
                fail("open load carried power")
        elif name == "reversed-dc-load":
            if load["meanV"] >= 0 or load["watts"] <= 0:
                fail("reversed load polarity or power")
        elif name == "dc-link-short":
            if load["rmsV"] > max(1.0, 0.05 * baseline["rmsV"]):
                fail("DC link short retained load voltage")
        elif load["meanV"] <= 0 or load["watts"] <= 0:
            if name != "positive-bus-split" or not blocked_positive_leg(r):
                fail("rectifier lost positive load output")
        if name in ("positive-bus-split", "negative-leg-open"):
            disconnected = ("highA", "highB") if name == "positive-bus-split" else ("lowA",)
            if any(r[leg]["rmsA"] > .01 for leg in disconnected):
                fail("disconnected rectifier leg carried current")
        if name in ("secondary-phase-open", "secondary-neutral-open"):
            if max(r[k]["rmsA"] for k in ("lowA", "highA")) > .01:
                fail("open winding supplied bridge current")
        if name == "two-primary-phases-open":
            for p in "AB":
                # An open winding can develop induced voltage. Its 1 Gohm probe
                # is the only return for current at the disconnected terminal.
                if r["winding"+p]["rmsA"] > r["primary"+p]["rmsV"] / 1e9 + 1e-5:
                    fail("disconnected primary carried external current")
        if name == "secondary-line-to-line" and abs(r["txA"]["endV"]-r["txB"]["endV"]) > 4:
            fail("shorted phase terminals differ by more than 4 V")
        if name == "secondary-line-to-neutral" and r["txA"]["rmsV"] > 4:
            fail("phase-to-neutral short retained secondary voltage")
        if name == "bridge-diode-bypass" and r["highB"]["rmsV"] > 4:
            fail("bypassed rectifier retained voltage")
        if name == "reversed-secondary":
            # The neutral now meets the dotted terminal. The undotted terminal feeds the leg.
            phase = [-r["txA"]["endV"], r["txB"]["endV"], r["txC"]["endV"]]
            span = max(phase)-min(phase)
            if abs(load["endV"]-span) > 4 + .05*span:
                fail("load did not follow the reversed winding")
        return

    main_open = name in ("source-feed-open", "return-open", "double-fault", "standby-supply-transfer")
    aux_connected = name in ("unequal-parallel-sources", "double-fault", "standby-supply-transfer")
    if main_open and r["exciter"]["rmsA"] > near_open:
        fail("disconnected main source carried current")
    if not main_open and r["exciter"]["meanA"] >= 0:
        fail("main source did not supply the load")
    if name == "standby-feed-to-return":
        if abs(r["aux"]["meanA"] + .06) > .002 or load["watts"] <= 0:
            fail("grounded 6 V standby feed did not draw 60 mA through 100 ohms or main load lost power")
    elif not aux_connected and r["aux"]["rmsA"] > near_open:
        fail("standby source carried current")
    if name == "diode-load-on-unrectified-feed":
        if r["diode"]["rmsA"] > near_open or abs(r["diodeLoad"]["meanV"]-load["meanV"]) > .1 or r["diodeLoad"]["watts"] <= 0:
            fail("miswired diode load did not receive bus voltage independently of the open diode")
    if aux_connected:
        for source, volts in (("aux", 6), ("exciter", 12)):
            if main_open and source == "exciter":
                continue
            expected = (load["meanV"] - volts) / 100
            if abs(r[source]["meanA"] - expected) > .002:
                fail(source+" current direction or magnitude disagrees with its feed resistor")
    if name == "standby-supply-transfer" and (r["aux"]["meanA"] >= 0 or not 0 < load["meanV"] < 6 or load["watts"] <= 0):
        fail("standby supply did not power the load through its feed resistor")
    if name == "diode-load-open":
        if max(r[key]["rmsA"] for key in ("diode", "diodeLoad")) > near_open:
            fail("open diode branch carried current")
        if load["watts"] <= 0:
            fail("opening the diode branch interrupted the parallel load")
    if name == "bus-short" and load["rmsV"] > .1:
        fail("shunted load retained voltage")
    if name in ("capacitor-discharge-short", "double-fault") and r["cap"]["rmsV"] > .1:
        fail("shunted capacitor retained voltage")
    if name == "charged-capacitor-isolated" and (r["cap"]["rmsA"] > near_open or r["cap"]["endV"] <= 0):
        fail("isolated capacitor lost charge or carried load current")
    if name == "inductor-interrupted" and r["coilFeed"]["rmsA"] > near_open:
        fail("interrupted feed carried current")
    if name == "freewheeling-inductor" and (r["coilFeed"]["rmsA"] > near_open or r["coil"]["rmsV"] > .1):
        fail("freewheel loop retained inductive voltage or drew feeder current")
    if name == "reversed-diode" and r["diodeLoad"]["rmsA"] > near_open:
        fail("reverse-biased diode conducted")


def winding_storage(primary_a, secondary_a, model):
    lm, leakage, gain = model["magnetizing"], model["leakage"], model["gain"]
    common = lm*(primary_a + gain*secondary_a)
    fp = common + leakage*primary_a
    fs = gain*common + leakage*secondary_a
    return fp, fs, .5*(fp*primary_a + fs*secondary_a)


def check_winding_window(readings, before, models, fail):
    for phase in "ABC":
        primary, copper, meter = ("winding"+phase,"copper"+phase,"meter"+phase)
        if not before.get(primary) or not before.get(copper):
            fail("missing pre-switch winding state "+phase)
            continue
        model = models["tx"+phase]
        initial = winding_storage(before[primary]["endA"], -before[copper]["endA"], model)
        final = winding_storage(readings[primary]["endA"], -readings[copper]["endA"], model)
        integral = (.05*readings[primary]["meanV"], .05*(readings[meter]["meanV"] + readings[copper]["meanV"]),
                    readings[primary]["workJ"])
        for i, quantity in enumerate(("primary flux","secondary flux","stored energy")):
            change = final[i]-initial[i]
            if abs(change-integral[i]) > 1e-7 + .01*max(abs(change),abs(initial[i]),abs(final[i]),abs(integral[i])):
                fail(phase+" winding "+quantity+" disagrees with window integral")


def valid_junction_heat(event):
    # A surge may destroy a cold junction. Check actual stored heat for both paths.
    rating = event.get("ratedWatts")
    heat = event["storedJoules"]
    rise = event["temperatureKelvin"] - 293.15
    return (rating is not None and math.isfinite(rating) and rating > 0
            and math.isfinite(heat) and heat >= 0 and rise >= 0
            and math.isclose(heat, rating * rise / 100.0, rel_tol=1e-6, abs_tol=1e-9))


def observe_window(run, fault, active, switch, ticks, min_tps, max_ms, name, dc, baseline=None, before=None, delivered=None):
    first = switch["tick"]
    last = None
    start_ns = end_ns = None
    durations, spark, loads = [], [], []
    periods = {}
    first_window = last_readings = target_peak = world_peak = None
    failures = {}
    first_failed = None
    first_electrical_failure = None
    first_wiring_failure = None
    previous_end = None
    events = []
    if delivered is None:
        delivered = set()
    damaged = set()
    damage_observations = []
    switch_verified = None
    timings = []
    phase_samples = []
    sampling_error = None
    for index in range(ticks):
        try:
            deadline = time.monotonic() + 120
            while (s := run("next-sample")) is None:
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"No server sample after tick {last or first}")
                time.sleep(.025)
            if "sampleError" in s:
                raise RuntimeError(s["sampleError"])
        except (RuntimeError, ValueError, OSError, KeyError) as error:
            sampling_error = str(error)
            failures[sampling_error] = failures.get(sampling_error, 0) + 1
            break
        tick = s["tick"]
        end_ns = s["nanoTime"]

        def fail(reason):
            nonlocal first_failed
            if first_failed is None:
                first_failed = tick
            failures[reason] = failures.get(reason, 0) + 1

        def electrical(reason):
            nonlocal first_electrical_failure
            if first_electrical_failure is None:
                first_electrical_failure = tick
            fail(reason)

        if last is not None and tick != last + 1:
            fail(f"nonconsecutive samples {last} to {tick}")
        last = tick
        if start_ns is None:
            start_ns = s["nanoTime"]
        for event in s["events"]:
            if event["outcome"] == "DELIVERED" and event["action"] == "DAMAGE" and not event["present"]:
                damaged.add(event["recipient"])
                # A correctly delivered device failure still prevents intact-fixture recovery.
                # Preserve the actual event and wire losses even when the next edit fails.
                damage_observations.append({"tick":tick, "event":event, "missingWires":s["missing"],
                                            "activeFaultWires":s["addedFaultWires"]})
                electrical("fixture damaged by protection: " + event["recipient"])
        def intact(wire):
            return all(endpoint.split(".")[0] not in damaged for endpoint in wire)
        def intact_wires(wires):
            return sorted(wire for wire in wires if intact(wire))
        matches = (intact_wires(s["missing"]) == intact_wires(fault["remove"] if active else [])
                   and intact_wires(s["addedFaultWires"]) == intact_wires(fault["add"] if active else []))
        if switch_verified is None:
            switch_verified = matches and not damaged
        if not matches:
            first_wiring_failure = first_wiring_failure or tick
            fail("switch wiring did not match requested endpoints")
        if (dc and s["sourceVolts"] != [12, 6]) or (not dc and (s["rpm"] != 256 or s["excitation"] != 4)):
            electrical("source settings changed")
        for event in s["events"]:
            if (not event["id"] or not event["branch"] or event["time"] != event["boundary"]
                    or not (tick-1)*.05-1e-8 <= event["time"] <= (tick+1)*.05+1e-8
                    or event["outcome"] != "DELIVERED" or event["action"] != "DAMAGE" or event["present"]):
                electrical("invalid fixture protection delivery "+str(event))
            key = (event["session"], event["id"])
            if key in delivered:
                electrical("duplicate fixture protection delivery "+str(key))
            delivered.add(key)
            if not (math.isfinite(event["storedJoules"]) and event["storedJoules"] >= 0
                    and math.isfinite(event["temperatureKelvin"]) and event["temperatureKelvin"] > 0):
                electrical("invalid protection energy or temperature "+str(event))
            rating = event.get("ratedWatts")
            if rating is not None and not valid_junction_heat(event):
                electrical("rectifier damage disagrees with stored heat " + str(event))
            events.append(event)
        owners = set(s["branchDomains"].values())
        domains = [d for d in s["domains"] if d["session"] in owners]
        timings.append({"tick": tick, "targetSessions": sorted(x for x in owners if x),
                        "domains": s["domains"], "sparkTps5s": s["sparkTps5s"],
                        "captureToDeliveryMs": s.get("captureToDeliveryMs")})
        if None in owners or len(domains) != len(owners) or not domains:
            electrical("fixture branch missing from current solve")
        if s["domains"]:
            world = max(s["domains"], key=lambda d: d["solveMs"])
            if world_peak is None or world["solveMs"] > world_peak["solveMs"]:
                world_peak = world
        if domains:
            target = max(domains, key=lambda d: d["solveMs"])
            durations.append(target["solveMs"])
            status = "accepted" if all(d["status"] == "READY" and not d["skips"] for d in domains) else "rejected"
            period = "first" if index == 0 else "subsequent"
            periods.setdefault(period + "-" + status, []).append(target["solveMs"])
            if target_peak is None or target["solveMs"] > target_peak["solveMs"]:
                target_peak = target
            if target["solveMs"] > max_ms:
                fail("target domain solve exceeded limit")
        for d in domains:
            if d["status"] != "READY" or d["completed"] != d["tick"] or d["skips"]:
                electrical(d["reason"])
        if isinstance(s["sparkTps5s"], (float, int)) and math.isfinite(s["sparkTps5s"]):
            spark.append(s["sparkTps5s"])
        else:
            fail("missing spark TPS")
        r = s["readings"]
        windows = {round((d["completed"] + 1)*.05, 8) for d in domains}
        if (len(windows) != 1 or any(d["status"] != "READY" or d["skips"] or d["completed"] != tick-1 for d in domains)
                or not all(v and all(math.isfinite(v[k]) for k in
                ("endV","meanV","rmsV","rmsA","endA","meanA","watts","workJ","dissipatedJ"))
                and abs(v["to"]-v["from"]-.05) < 1e-8 and round(v["to"], 8) in windows
                and abs(v["to"]-tick*.05) < 1e-8 for v in r.values())):
            electrical("missing, stale or invalid fixture readings")
            continue
        end = r["load"]["to"]
        if previous_end is not None and abs(end-previous_end-.05) > 1e-8:
            electrical("accepted windows not contiguous")
        previous_end = end
        if first_window is None:
            first_window = {"tick":tick, "readings":r}
            if before and not dc:
                check_winding_window(r,before,s["windingModels"],electrical)
            if dc and before:
                for k,field,flow,scale in (("cap","endV","meanA",s["farads"]),("coil","endA","meanV",s["henries"])):
                    if not before.get(k):
                        electrical("missing pre-switch "+k+" reading")
                        continue
                    old, new = before[k][field], r[k][field]
                    change = scale * (new-old)
                    integrated = .05*r[k][flow]
                    # Opening a current cutset can dissipate magnetic energy in the topology edit.
                    if abs(change-integrated) > 1e-7 + .01*max(abs(scale*old),abs(scale*new),abs(integrated)):
                        electrical(k+" storage continuity disagrees with integrated flow")
                    delta_j = .5*scale*(new*new-old*old)
                    if abs(delta_j-r[k]["workJ"]) > 1e-7 + .015*max(abs(delta_j),abs(r[k]["workJ"])):
                        electrical(k+" stored energy change disagrees with window work")
        last_readings = r
        if index >= ticks//2:
            load = r["load"]
            loads.append(load)
            if not dc and (not active or name == "reversed-secondary"):
                phase_samples.append([(r["primary"+p]["endV"], r["tx"+p]["endV"]) for p in "ABC"])
            if not active:
                if load["meanV"] <= 0 or load["watts"] <= 0:
                    electrical("healthy load did not receive power")
            elif baseline is not None or name != "dc-link-short":
                check_fault(name,r,baseline,electrical)
    sampled = len(timings)
    elapsed_ns = end_ns - switch["samplingStartNanos"] if sampled else 0
    tps = sampled*1e9/elapsed_ns if elapsed_ns > 0 else None
    if tps is not None and tps < min_tps:
        fail("effective TPS below limit")
    average = {k:sum(v[k] for v in loads)/len(loads) for k in ("rmsV","meanV","watts")} if loads else None
    if active and name in ("positive-bus-split", "negative-leg-open") and baseline and average:
        if average["meanV"] <= 0 or average["watts"] <= 0:
            electrical("partial rectification lost positive mean load output")
        if average["meanV"] >= .99 * baseline["meanV"]:
            electrical("partial rectification did not reduce steady mean load voltage")
    if not active and baseline and average:
        for k in ("rmsV","watts"):
            if abs(average[k]-baseline[k]) > .05*abs(baseline[k]) + .001:
                electrical("recovered load "+k+" disagrees with baseline")
    for p, pairs in zip("ABC", zip(*phase_samples)):
        # Both voltage probes use dot-to-return orientation, including when A is rewired at the bridge.
        dot = sum(a*b for a,b in pairs)
        norm = math.sqrt(sum(a*a for a,b in pairs)*sum(b*b for a,b in pairs))
        if norm == 0 or dot < .95*norm:
            electrical("winding "+p+" secondary out of phase with primary")
    from statistics import median
    def distribution(values):
        values = sorted(values)
        return {"samples":len(values), "medianMs":median(values),
                "p95Ms":values[math.ceil(.95*len(values))-1], "peakMs":values[-1]}
    durations.sort()
    return {"ticks":ticks,"sampledTicks":sampled,"samplingError":sampling_error,
            "switchTick":first,"firstTick":timings[0]["tick"] if sampled else None,"lastTick":last,"firstFailedTick":first_failed,
            "firstElectricalFailureTick":first_electrical_failure,"firstWiringFailureTick":first_wiring_failure,
            "protectionEvents":events,"damagedDevices":sorted(damaged),"damageObservations":damage_observations,"timings":timings,
            "initialSwitchVerified":switch_verified,"wiringVerified":switch_verified and first_wiring_failure is None,
            "electricalPassed":first_electrical_failure is None and sampled == ticks,
            "firstAccepted":first_window,"lastReadings":last_readings,"steadyLoad":average,
            "sparkMinTps5s":min(spark,default=None),"effectiveTps":tps,
            "firstSampleMs":(start_ns-switch["samplingStartNanos"])/1e6 if sampled else None,
            "solveTimes":{k:distribution(v) for k,v in periods.items()},
            "targetPeak":target_peak,"worldPeak":world_peak,"maxDomainMs":max(durations,default=None),
            "p95TargetMs":durations[math.ceil(.95*len(durations))-1] if durations else None,"failures":failures}


def run_sweep(run_scene, origin, port, min_tps, max_ms, checkpoint=None, modes=("independent", "continuous"), fixture=None, case_name=None):
    result = {"scenario": "wiring-faults", "passed": True, "fixtures": [],
              "limits": {"minEffectiveTps": min_tps, "maxDomainSolveMs": max_ms}}
    # Reuse a recovered independent bench only after its loaded recovery passed.
    # The continuous run keeps its edit history on a separate fixture.
    jobs = [(scenario, site, [(k,v) for k,v in cases.items() if case_name is None or k == case_name], mode)
            for mode in modes
            for scenario, site, cases in (("dc-fault-bench", [origin[0]+16,*origin[1:]], DC),
                                         ("full-wave", list(origin), BRIDGE))
            if (fixture is None or scenario == fixture) and (case_name is None or case_name in cases)]
    if not jobs:
        raise ValueError("No matching wiring fixture and fault case")
    next_height = {scenario: origin[1]+5 for scenario in ("dc-fault-bench", "full-wave")}
    def fresh_site(scenario, site):
        while True:
            candidate = [site[0], next_height[scenario], site[2]]
            next_height[scenario] += 5
            if run_scene("inspect", origin=candidate, port=port, scenario=scenario)["empty"]:
                return candidate
    while jobs:
        scenario, site, cases, mode = jobs.pop(0)
        fresh = site is None or mode == "continuous"
        dc = scenario == "dc-fault-bench"
        record = {"mode":mode,"scenario":scenario,"origin":site,"cases":{}}
        result["fixtures"].append(record)
        owned = False
        pending_wiring = None
        try:
            if fresh:
                base = [origin[0] + (16 if dc else 0), *origin[1:]]
                site = fresh_site(scenario, base)
                record["origin"] = site
            run = partial(run_scene, origin=site, port=port, scenario=scenario)
            setup_tick = None
            if run("inspect")["empty"]:
                setup_tick = run("setup")["tick"]
            deadline = time.monotonic()+30
            while True:
                try:
                    before = run("observe")
                    if setup_tick is None or before["tick"] > setup_tick:
                        break
                    if time.monotonic() >= deadline:
                        raise RuntimeError("World tick did not advance after placement")
                    time.sleep(0.05)
                except RuntimeError as e:
                    if "Terminal unavailable" not in str(e) or time.monotonic()>deadline:
                        raise
                    time.sleep(.1)
            owned = True
            run("stop")
            if before["missing"]:
                while not dc and run("observe")["rpm"] != 0:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Drive did not stop before wiring")
                    time.sleep(0.05)
                run("connect")
            launched = run("start",fault={"remove":[],"add":[],"captureEvent":scenario+"-startup"})
            deadline = time.monotonic()+20
            while True:
                ready = run("observe")
                if ready["tick"]>launched["tick"] and (ready["sourceVolts"]==[12,6] if dc else ready["rpm"]==256 and ready["excitation"]==4):
                    break
                if time.monotonic()>deadline:
                    raise RuntimeError("Fixture did not reach operating conditions")
                time.sleep(.1)
            empty = {"remove":[],"add":[],"samples":20,"captureEvent":scenario+"-"+mode+"-baseline"}
            delivered = set()
            started = run("sample-window",fault=empty)
            record["baseline"] = observe_window(run,empty,False,started,20,min_tps,max_ms,"baseline",dc,delivered=delivered)
            if checkpoint:
                checkpoint(result)
            before_switch = record["baseline"]["lastReadings"]
            baseline = record["baseline"]["steadyLoad"]
            healthy = record["baseline"]["electricalPassed"] and record["baseline"]["wiringVerified"]
            if not healthy:
                if mode == "independent" and not fresh:
                    jobs.insert(0, (scenario, None, cases, mode))
                raise RuntimeError("Fixture did not establish a healthy loaded baseline")
            for case_index, (name,(remove,add)) in enumerate(cases):
                fault = {"remove":[w.split() for w in remove],"add":[w.split() for w in add]}
                case = record["cases"][name] = {"wiring":fault,"passed":False,
                    "independentFaultAssessment":mode == "independent" and healthy}
                pending_wiring = fault
                try:
                    switched = run("apply-wiring",fault=dict(fault,samples=100,captureEvent=scenario+"-"+name))
                    before_switch = switched["beforeStorage"] or before_switch
                    case["fault"] = observe_window(run,fault,True,switched,100,min_tps,max_ms,name,dc,baseline,before_switch,delivered)
                    if checkpoint:
                        checkpoint(result)
                finally:
                    repaired = run("restore-wiring",fault=dict(fault,samples=20,captureEvent=scenario+"-restore-"+name))
                    pending_wiring = None
                case["recovery"] = observe_window(run,fault,False,repaired,20,min_tps,max_ms,name,dc,baseline,repaired["beforeStorage"] or case["fault"]["lastReadings"],delivered)
                before_switch = case["recovery"]["lastReadings"]
                case["passed"] = not any(w["failures"] for w in (record["baseline"],case["fault"],case["recovery"]))
                result["passed"] &= case["passed"]
                if checkpoint:
                    checkpoint(result)
                print(f"{scenario} {name}: {case['passed']} (target peak {case['fault']['maxDomainMs']} ms)",flush=True)
                healthy = (case["recovery"]["electricalPassed"] and case["recovery"]["wiringVerified"]
                           and not case["fault"]["damagedDevices"] and not case["recovery"]["damagedDevices"])
                if not case["fault"]["wiringVerified"] or not case["recovery"]["wiringVerified"]:
                    break
                if mode == "independent" and not healthy:
                    break
        except (RuntimeError,ValueError,OSError,KeyError) as e:
            result["passed"] = False
            record["error"] = str(e)
            print(f"{scenario} stopped: {e}", flush=True)
        finally:
            if owned:
                try:
                    stopped = run("stop", fault=pending_wiring)
                    record["stoppedSources"] = stopped["stopped"]
                    final = run("observe")
                    deadline = time.monotonic() + 5
                    while not dc and final["rpm"] != 0 and time.monotonic() < deadline:
                        time.sleep(0.05)
                        final = run("observe")
                    record["restored"] = not final["missing"] and (final["sourceVolts"]==[0,0] if dc else final["rpm"]==0)
                    result["passed"] &= record["restored"]
                except (RuntimeError,ValueError,OSError,KeyError) as e:
                    record["shutdownError"] = str(e)
                    result["passed"] = False
        remaining = [(n, edits) for n, edits in cases if n not in record["cases"]]
        if mode == "independent" and remaining and record["cases"]:
            jobs.insert(0, (scenario, None, remaining, mode))
    return result
