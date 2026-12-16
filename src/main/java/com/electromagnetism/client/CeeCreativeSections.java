package com.electromagnetism.client;

import com.electromagnetism.registry.ModCreativeTabs.Section;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.Font;
import net.minecraft.client.gui.GuiGraphics;
import net.minecraft.network.chat.Component;
import net.minecraft.world.item.Item;
import net.minecraft.world.item.ItemStack;
import net.minecraft.world.level.ItemLike;

import java.util.ArrayList;
import java.util.Collections;
import java.util.EnumMap;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

public final class CeeCreativeSections {
    private static final int COLUMNS = 9;
    private static final int VISIBLE_ROWS = 5;
    private static final int WIDTH = COLUMNS * 18;
    private final Map<Integer, Section> headers = new LinkedHashMap<>();
    private int scrollRows;

    // Only pad the screen's working list. Search and other consumers keep real stacks only.
    public void arrange(List<ItemStack> items, List<Section> sections) {
        Map<Item, Section> categories = new HashMap<>();
        for (Section section : sections) {
            for (ItemLike entry : section.entries)
                categories.put(entry.asItem(), section);
        }
        Map<Section, List<ItemStack>> groups = new EnumMap<>(Section.class);
        for (ItemStack stack : items) {
            Section section = categories.getOrDefault(stack.getItem(), sections.getFirst());
            groups.computeIfAbsent(section, key -> new ArrayList<>()).add(stack);
        }

        headers.clear();
        items.clear();
        for (Section section : sections) {
            List<ItemStack> group = groups.get(section);
            if (group == null)
                continue;

            headers.put(items.size() / COLUMNS, section);
            items.addAll(Collections.nCopies(COLUMNS, ItemStack.EMPTY));
            items.addAll(group);
            items.addAll(Collections.nCopies(Math.floorMod(-group.size(), COLUMNS), ItemStack.EMPTY));
        }
        scrollRows = Math.max(0, items.size() / COLUMNS - VISIBLE_ROWS);
    }

    public void render(GuiGraphics graphics, float scroll) {
        Font font = Minecraft.getInstance().font;
        int firstRow = Math.round(scroll * scrollRows);
        for (int row = 0; row < VISIBLE_ROWS; row++) {
            Section section = headers.get(firstRow + row);
            if (section == null)
                continue;

            int x = 8;
            int y = 17 + row * 18;
            Component title = Component.translatable("electromagnetism.section." + section.name().toLowerCase(Locale.ROOT));
            // One recessed slot across the row, with neutral top-right and bottom-left corners.
            graphics.fill(x, y, x + WIDTH, y + 18, 0xFF8B8B8B);
            graphics.fill(x, y, x + WIDTH - 1, y + 17, 0xFF373737);
            graphics.fill(x + 1, y + 1, x + WIDTH, y + 18, 0xFFFFFFFF);
            graphics.fill(x + 1, y + 1, x + WIDTH - 1, y + 17, 0xFFC6C6C6);
            graphics.fill(x + 2, y + 2, x + font.width(title) + 8, y + 16, 0xFF909090);
            graphics.drawString(font, title, x + 5, y + 5, 0xFFFFFF, true);
        }
    }
}
