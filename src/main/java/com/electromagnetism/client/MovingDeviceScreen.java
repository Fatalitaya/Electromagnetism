package com.electromagnetism.client;

import com.electromagnetism.integration.cee.moving.MovingControls.*;
import com.simibubi.create.content.contraptions.AbstractContraptionEntity;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.GuiGraphics;
import net.minecraft.client.gui.components.Button;
import net.minecraft.client.gui.screens.Screen;
import net.minecraft.network.chat.Component;
import net.neoforged.neoforge.network.PacketDistributor;

final class MovingDeviceScreen extends Screen {
    private View view;
    private int age;
    private int lastUpdate;

    private MovingDeviceScreen(View view, Component title) {
        super(title);
        this.view = view;
    }

    static void receive(View view) {
        var game = Minecraft.getInstance();
        if (game.level == null || !(game.level.getEntity(view.entity()) instanceof AbstractContraptionEntity entity)
                || entity.getContraption() == null) return;
        if (game.screen instanceof MovingDeviceScreen screen && screen.view.owner().equals(view.owner())) {
            screen.view = view;
            if (view.kind().equals("panel")) screen.rebuildWidgets();
            screen.lastUpdate = screen.age;
        } else if (view.open()) {
            var part = entity.getContraption().getBlocks().get(view.pos());
            if (part != null) game.setScreen(new MovingDeviceScreen(view, part.state().getBlock().getName()));
        }
    }

    private void request(int action) {
        PacketDistributor.sendToServer(new Action(view.entity(), view.pos(), view.owner(), action));
    }

    private String[] panelLabels() {
        String labels = view.settings().getString();
        return labels.isEmpty() ? new String[0] : labels.split("[|]");
    }

    @Override protected void init() {
        String[] keys = switch (view.kind()) {
            case "meter" -> new String[]{"I / O", "electromagnetism.scope.reset"};
            case "holder" -> new String[]{"1   I / O", "2   I / O"};
            case "panel" -> panelLabels();
            case "tap" -> new String[]{"-5%", "+5%"};
            case "source" -> new String[]{"-1 V", "+1 V", "-1 Hz", "+1 Hz", "-15°", "+15°"};
            case "resistor" -> new String[]{"R ÷2", "R ×2"};
            case "generator" -> new String[]{"wave","frequency_up","frequency_down","amplitude_up","amplitude_down",
                    "offset_up","offset_down","enabled","frequency_50","frequency_60"};
            default -> new String[0];
        };
        for (int i = 0; i < keys.length; i++) {
            final int action = i;
            var label = view.kind().equals("generator") ? Component.translatable("electromagnetism.generator." + keys[i])
                    : keys[i].startsWith("electromagnetism.") ? Component.translatable(keys[i]) : Component.literal(keys[i]);
            addRenderableWidget(Button.builder(label, b -> request(action))
                    .bounds(width / 2 - 150 + (i % 2) * 152, height / 2 - 25 + (i / 2) * 23, 148, 20).build());
        }
    }

    @Override public boolean isPauseScreen() { return false; }

    @Override public void tick() {
        if (++age - lastUpdate > 30) onClose();
        else if (age % 5 == 0) request(-1);
    }

    @Override public void render(GuiGraphics g, int mouseX, int mouseY, float partial) {
        super.render(g, mouseX, mouseY, partial);
        int x = width / 2, y = height / 2;
        g.drawCenteredString(font, title, x, y - 90, 0xff80ded0);
        if (!view.kind().equals("panel")) g.drawCenteredString(font, view.settings(), x, y - 68, 0xffeeeeee);
        g.drawCenteredString(font, view.reading(), x, y - 48, 0xffffffff);
    }
}
