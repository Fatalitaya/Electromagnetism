package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeDeviceIdentity;
import com.electromagnetism.integration.cee.CeeSimulationAccess;

import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.commands.Commands;
import net.minecraft.network.chat.Component;
import net.neoforged.neoforge.event.RegisterCommandsEvent;

/** Administrative commands apply to the command source's dimension. */
public final class NativeDiagnosticsCommands {
    private NativeDiagnosticsCommands() {}
    public static void register(RegisterCommandsEvent event) {
        event.getDispatcher().register(Commands.literal("electromagnetism").requires(source->source.hasPermission(2))
                .then(Commands.literal("native")
                        .then(Commands.literal("coverage").executes(context->{
                            var source=context.getSource();var sd=InfrastructureSavedData.load(source.getLevel());
                            var inventory=((CeeSimulationAccess)sd.ticker).electromagnetism$inspectInputs();
                            var captured=inventory.inputs().stream().map(input->input.id()).collect(java.util.stream.Collectors.toSet());
                            for(var device:sd.deviceSD.getDevices()) {
                                var identity=device instanceof CeeDeviceIdentity owner?owner.electromagnetism$nativeIdentity():null;
                                boolean capturedDevice = captured.contains(identity);
                                if (source.isPlayer()) {
                                    String key = capturedDevice ? "captured" : "blocked";
                                    source.sendSuccess(() -> Component.translatable("electromagnetism.command." + key,
                                            device.type.id().toString(), device.pos.toShortString()), false);
                                } else {
                                    String state = capturedDevice ? "adapted" : "blocked";
                                    source.sendSuccess(() -> Component.literal(device.type.id() + " at " + device.pos
                                            + " id=" + identity + " " + state), false);
                                }
                            }
                            for(var reason:inventory.blockers())source.sendFailure(Component.literal(reason));
                            source.sendSuccess(() -> Component.translatable("electromagnetism.command.coverage",
                                    inventory.inputs().size(), inventory.blockers().size()), false);
                            return inventory.blockers().isEmpty()?1:0;
                        }))
                        .then(Commands.literal("status").executes(context->{
                            var source=context.getSource();var access=(CeeSimulationAccess)InfrastructureSavedData.load(source.getLevel()).ticker;
                            var status=access.electromagnetism$nativeStatus();
                            source.sendSuccess(()->Component.literal(status.status()+": "+status.reason()),false);
                            access.electromagnetism$nativeProgress().ifPresent(p -> source.sendSuccess(() -> {
                                if (source.isPlayer())
                                    return Component.translatable("electromagnetism.command.timing", p.domains().size(),
                                            String.format(java.util.Locale.ROOT, "%.2f", p.captureToDeliveryNanos() / 1e6));
                                return Component.literal("Tick " + p.tick() + " captureNanos=" + p.captureNanos()
                                        + " captureToDeliveryNanos=" + p.captureToDeliveryNanos() + " waitNanos=" + p.waitNanos()
                                        + " " + p.timings() + " " + p.requests() + " " + p.domains()
                                        + " " + CircuitMetrics.of(source.getLevel()).snapshot());
                            }, false));
                            return 1;
                        }))
                        .then(Commands.literal("resume_missing_inputs").executes(context->{
                            context.getSource().sendSuccess(()->Component.translatable("electromagnetism.command.retry"),false);
                            return 1;
                        }))));
    }
}
