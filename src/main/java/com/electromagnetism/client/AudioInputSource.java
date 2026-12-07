package com.electromagnetism.client;
import net.minecraft.core.BlockPos;
public interface AudioInputSource {
    short[] capture(BlockPos microphone,int samples,int sampleRate);
    default void close(){}
}
