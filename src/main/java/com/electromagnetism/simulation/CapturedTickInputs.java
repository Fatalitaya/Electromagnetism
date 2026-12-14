package com.electromagnetism.simulation;

import java.util.*;
import com.electromagnetism.simulation.SimulationCoordinator.Frame;
import static com.electromagnetism.simulation.SimulationProtocol.*;

/** Computes ordered edits from frozen frames without accessing live devices or worker state. */
final class CapturedTickInputs {
    // Owned by one scheduler. An immutable frame can be reused across accepted ticks and retries.
    private Frame intervalFrame;
    private List<IntervalValue> intervals;
    private Frame layoutFrame;
    private int[] branchSlots;
    private int[] deviceSlots;

    List<TickEdit> edits(Revision cursor, Frame previous, Frame frozen, boolean refresh,
                                double time, double target, boolean liveTick, boolean blockingWorld) {
        var edits=new ArrayList<TickEdit>();
        boolean ordered = sameSize(frozen, previous) && (frozen == previous || orderedBindingsMatch(frozen, previous));
        boolean bindingsMatch = ordered || sameUnorderedBindings(frozen, previous);
        boolean topologyChanged=refresh || !bindingsMatch;
        boolean modelsChanged=topologyChanged || !sameParameters(frozen, previous, ordered);
        if (modelsChanged || !frozen.waveforms().equals(previous.waveforms())) {
            boolean audio=hasAudio(frozen);
            boolean previousAudio=previous!=null && hasAudio(previous);
            boolean rebind=previous==null || refresh || audio!=previousAudio || !previous.waveforms().equals(frozen.waveforms());
            // Unsubscribe before removing probe terminals. New bindings get new identities.
            // Restoring the same binding preserves sampler history.
            if(rebind && (previous==null || !previous.waveforms().isEmpty())) {
                var unsubscribe=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.addExact(cursor.sequence(),1));
                edits.add(new WaveformSubscription(unsubscribe,List.of(),4096,256,256));cursor=unsubscribe;
            }
            if(modelsChanged) {
                var next=new Revision(cursor.session(),topologyChanged?Math.addExact(cursor.topology(),1):cursor.topology(),Math.addExact(cursor.parameters(),1),Math.addExact(cursor.sequence(),1));
                if(topologyChanged)edits.add(new Topology(next,frozen.devices(),frozen.branches(),frozen.removalDisposition()));
                else edits.add(new Parameters(next,frozen.devices().stream().filter(d->!d.model().equals("ports")).toList(),frozen.branches().stream().map(b->new BranchParameters(b.id(),b.model(),b.parameters(),b.audio())).toList()));
                cursor=next;
            }
            if(rebind && !frozen.waveforms().isEmpty()) {
                var subscription=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.addExact(cursor.sequence(),1));
                var channels=frozen.waveforms().stream().map(c->{
                    if(c.voltmeter())return c;
                    String key=subscription.session()+"/"+subscription.sequence()+"/"+c.channel()+"/"+c.positive()+"/"+c.negative();
                    return new WaveformChannel(UUID.nameUUIDFromBytes(key.getBytes(java.nio.charset.StandardCharsets.UTF_8)),c.positive(),c.negative());
                }).toList();
                // Each request covers at most one 50 ms input boundary, or 800 samples per channel
                // at 16 kHz.
                edits.add(new WaveformSubscription(subscription,channels,audio?16000:4096,audio?2000:256,audio?1024:256));cursor=subscription;
            }
        }
        if(time<target && (liveTick || previous!=frozen && time <= target-0.05+1e-12)) {
            var inputs=intervalValues(frozen, blockingWorld ? time : null, ordered && previous == layoutFrame);
            if(!inputs.isEmpty()) {
                var inputRevision=new Revision(cursor.session(),cursor.topology(),cursor.parameters(),Math.incrementExact(cursor.sequence()));
                edits.add(new IntervalInputs(inputRevision,time,target,inputs));
            }
        }
        return edits;
    }

    private static boolean hasAudio(Frame frame) {
        return frame.branches().stream().anyMatch(b -> switch (b.model()) {
            case "voltage_controlled_gain", "broadcast_receiver", "broadcast_transmitter", "audio_source", "radio_transmitter", "carrier_mixer" -> true;
            default -> false;
        });
    }

    private static final Set<String> SHAFT_MODELS =
            Set.of("shaft_boundary", "ac_shaft", "field_shaft", "field_ac_shaft");

    private static Map<String,Double> staticParameters(String model,Map<String,Double> values) {
        if (model.equals("ideal_transformer")) return Map.of();
        if (model.equals("coupled_windings")) {
            var parameters = new HashMap<>(values);
            parameters.remove("secondaryOhms");
            return parameters;
        }
        if (!SHAFT_MODELS.contains(model)) return values;
        var parameters=new HashMap<>(values);
        parameters.remove("radiansPerSecond");
        return parameters;
    }
    private static boolean sameStaticValues(String model, Map<String,Double> a, Map<String,Double> b) {
        if (a == b || a.equals(b)) return true;
        String dynamic = switch (model) {
            case "ideal_transformer" -> "secondaryTurnsPerPrimaryTurn";
            case "coupled_windings" -> "secondaryOhms";
            default -> SHAFT_MODELS.contains(model) ? "radiansPerSecond" : null;
        };
        if (dynamic == null || a.size() != b.size() || !a.containsKey(dynamic) || !b.containsKey(dynamic)) return false;
        for (var field : a.entrySet()) {
            if (!field.getKey().equals(dynamic) && !field.getValue().equals(b.get(field.getKey()))) return false;
        }
        return true;
    }

    private static boolean sameParameters(Frame a, Frame b, boolean ordered) {
        if (ordered) return a == b || orderedParametersMatch(a, b);
        return a.devices().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet())
            .equals(b.devices().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet()))
            && a.branches().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet())
            .equals(b.branches().stream().map(d->List.of(d.id(),staticParameters(d.model(),d.parameters()))).collect(java.util.stream.Collectors.toSet()));
    }
    private static boolean orderedParametersMatch(Frame a, Frame b) {
        if (a.devices().size() != b.devices().size() || a.branches().size() != b.branches().size()) return false;
        for (int i = 0; i < a.devices().size(); i++) {
            var x = a.devices().get(i);
            var y = b.devices().get(i);
            if (!x.id().equals(y.id()) || !x.model().equals(y.model()) || !sameStaticValues(x.model(), x.parameters(), y.parameters()))
                return false;
        }
        for (int i = 0; i < a.branches().size(); i++) {
            var x = a.branches().get(i);
            var y = b.branches().get(i);
            if (!x.id().equals(y.id()) || !x.model().equals(y.model()) || !sameStaticValues(x.model(), x.parameters(), y.parameters()))
                return false;
        }
        return true;
    }

    private List<IntervalValue> intervalValues(Frame frame, Double intervalStart, boolean reuseLayout) {
        if (intervalFrame == frame) return intervals;
        var result = new ArrayList<IntervalValue>();
        boolean audio = false;
        if (!reuseLayout || layoutFrame == null) {
            branchSlots = java.util.stream.IntStream.range(0, frame.branches().size())
                    .filter(i -> dynamic(frame.branches().get(i).model())).toArray();
            deviceSlots = java.util.stream.IntStream.range(0, frame.devices().size())
                    .filter(i -> dynamic(frame.devices().get(i).model())).toArray();
        }
        layoutFrame = frame;
        for (int index : branchSlots) {
            var branch = frame.branches().get(index);
            audio |= branch.audio() != null;
            appendInterval(result, branch, intervalStart);
        }
        for (int index : deviceSlots) {
            appendInterval(result, NativeWireCodec.deviceBranch(frame.devices().get(index)), intervalStart);
        }
        // Audio sample origins follow the requested time boundary, even on a retry.
        intervals = List.copyOf(result);
        intervalFrame = audio ? null : frame;
        return intervals;
    }

    private static boolean dynamic(String model) {
        return SHAFT_MODELS.contains(model) || model.equals("ideal_transformer")
                || model.equals("coupled_windings") || SimulationProtocol.audioModel(model);
    }

    private static void appendInterval(List<IntervalValue> result, Branch b, Double intervalStart) {
        if(b.audio()!=null) {
            var audio=b.audio();
            result.add(intervalStart==null || intervalStart==audio.audioStart() ? audio
                    : new IntervalValue(b.id(),audio.owner(),audio.samples(),intervalStart,null));
        } else if (b.model().equals("ideal_transformer")) {
            result.add(new IntervalValue(b.id(), b.positive().device(), ScalarInput.TURNS_GAIN,
                    b.parameters().get("secondaryTurnsPerPrimaryTurn")));
        } else if (b.model().equals("coupled_windings")) {
            result.add(new IntervalValue(b.id(), b.positive().device(), ScalarInput.SECONDARY_OHMS,
                    b.parameters().get("secondaryOhms")));
        } else if(SHAFT_MODELS.contains(b.model()))
            result.add(new IntervalValue(b.id(),b.positive().device(),null,0,b.parameters().get("radiansPerSecond")));
    }

    /** Compare world instances and electrical wiring. Dynamic input values are handled separately. */
    static boolean sameBindings(Frame live,Frame historical) {
        return sameSize(live, historical) && (live == historical || orderedBindingsMatch(live, historical)
                || sameUnorderedBindings(live, historical));
    }

    private static boolean sameSize(Frame a, Frame b) {
        return a != null && b != null && a.devices().size() == b.devices().size()
                && a.branches().size() == b.branches().size();
    }

    private static boolean sameUnorderedBindings(Frame live, Frame historical) {
        if (!sameSize(live, historical)) return false;
        return live.devices().stream().map(d->List.of(d.id(),bindingModel(d.model()),d.ports())).collect(java.util.stream.Collectors.toSet())
                .equals(historical.devices().stream().map(d->List.of(d.id(),bindingModel(d.model()),d.ports())).collect(java.util.stream.Collectors.toSet()))
                && live.branches().stream().map(b->List.of(b.id(),b.positive(),b.negative(),bindingModel(b.model()),b.additionalPorts())).collect(java.util.stream.Collectors.toSet())
                .equals(historical.branches().stream().map(b->List.of(b.id(),b.positive(),b.negative(),bindingModel(b.model()),b.additionalPorts())).collect(java.util.stream.Collectors.toSet()));
    }

    private static boolean orderedBindingsMatch(Frame live, Frame historical) {
        for (int i = 0; i < live.devices().size(); i++) {
            var x = live.devices().get(i);
            var y = historical.devices().get(i);
            if (!x.id().equals(y.id()) || !bindingModel(x.model()).equals(bindingModel(y.model()))
                    || !x.ports().equals(y.ports())) return false;
        }
        for (int i = 0; i < live.branches().size(); i++) {
            var x = live.branches().get(i);
            var y = historical.branches().get(i);
            if (!x.id().equals(y.id()) || !bindingModel(x.model()).equals(bindingModel(y.model()))
                    || !x.positive().equals(y.positive()) || !x.negative().equals(y.negative())
                    || !x.additionalPorts().equals(y.additionalPorts())) return false;
        }
        return true;
    }

    private static String bindingModel(String model) {
        // Both names bind to ThermalResistor. A trip threshold change preserves the binding.
        return model.equals("thermal_fuse") ? "thermal_resistor" : model;
    }
}
