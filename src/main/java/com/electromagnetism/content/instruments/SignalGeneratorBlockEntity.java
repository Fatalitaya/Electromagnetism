package com.electromagnetism.content.instruments;

import com.electromagnetism.core.signal.SignalGenerator;
import java.math.BigDecimal;
import java.math.MathContext;
import java.util.Locale;
import net.minecraft.network.chat.Component;
import net.minecraft.core.*;
import net.minecraft.nbt.CompoundTag;
import net.minecraft.world.level.block.entity.BlockEntityType;
import net.minecraft.world.level.block.state.BlockState;

public class SignalGeneratorBlockEntity extends InstrumentBlockEntity {
    private SignalGenerator settings = new SignalGenerator(SignalGenerator.Wave.SINE, 2, 1, 0, false);
    public SignalGeneratorBlockEntity(BlockEntityType<?> type, BlockPos pos, BlockState state) { super(type,pos,state); }
    public SignalGenerator settings() { return settings; }
    public static Component describe(SignalGenerator settings) {
        String key = "electromagnetism.generator.";
        var wave = Component.translatable(key + settings.wave().name().toLowerCase(Locale.ROOT));
        var state = Component.translatable(key + (settings.enabled() ? "on" : "off"));
        if (settings.wave() == SignalGenerator.Wave.DC)
            return Component.translatable(key + "dc_status", wave, number(settings.amplitude() + settings.offset()), state);
        var line = Component.translatable(key + "status", wave, number(settings.frequency()), number(settings.amplitude()));
        if (settings.offset() != 0)
            line.append("   ").append(Component.translatable(key + "offset", number(settings.offset())));
        return line.append("   ").append(state);
    }

    private static String number(double value) {
        return BigDecimal.valueOf(value).round(new MathContext(4)).stripTrailingZeros().toPlainString();
    }

    public void adjust(int action) {
        var s = settings;
        settings = s.adjusted(action);
        if (!settings.equals(s)) com.electromagnetism.integration.cee.world.CircuitChanges.settingsChanged(level,worldPosition);
        notifyUpdate();
    }
    @Override protected void write(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.write(tag,registries,clientPacket);
        tag.putInt("Wave",settings.wave().ordinal()); tag.putDouble("Frequency",settings.frequency());
        tag.putDouble("Amplitude",settings.amplitude()); tag.putDouble("Offset",settings.offset()); tag.putBoolean("Enabled",settings.enabled());
    }
    @Override protected void read(CompoundTag tag, HolderLookup.Provider registries, boolean clientPacket) {
        super.read(tag,registries,clientPacket);
        var previous=settings;
        int wave=tag.getInt("Wave");
        settings=new SignalGenerator(SignalGenerator.Wave.values()[Math.clamp(wave,0,3)],
                tag.contains("Frequency")?tag.getDouble("Frequency"):2,
                tag.contains("Amplitude")?tag.getDouble("Amplitude"):1,tag.getDouble("Offset"),tag.getBoolean("Enabled"));
        if (!settings.equals(previous)) com.electromagnetism.integration.cee.world.CircuitChanges.settingsChanged(level,worldPosition);
    }
}
