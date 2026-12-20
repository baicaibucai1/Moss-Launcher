package dev.mossbridge.performance;

import net.minecraft.client.Minecraft;
import net.neoforged.neoforge.client.event.RenderFrameEvent;
import net.neoforged.neoforge.common.NeoForge;
import org.lwjgl.opengl.GL11;

public final class ClientMetrics {
    public static volatile int distanceLimit = Integer.MAX_VALUE;
    private static final boolean adaptive = Boolean.getBoolean("moss.adaptiveDistance");
    private static final boolean record = Boolean.getBoolean("moss.recordPerformance");
    private static final boolean limitBackground = Boolean.getBoolean("moss.backgroundFps");
    private static final FrameWindow frames = new FrameWindow();
    private static long start, last, gc;
    private static int slow, fast, previousLimit;
    private static boolean capped;

    static void register() {
        if (record || adaptive || limitBackground) NeoForge.EVENT_BUS.addListener(ClientMetrics::frame);
    }

    private static void frame(RenderFrameEvent.Post event) {
        var game = Minecraft.getInstance();
        var window = game.getWindow();
        boolean active = game.isWindowActive();
        if (limitBackground && !active && !capped && game.level != null) {
            previousLimit = window.getFramerateLimit();
            if (previousLimit > 30) { window.setFramerateLimit(30); capped = true; }
        } else if (capped && (active || game.level == null)) {
            if (window.getFramerateLimit() == 30) window.setFramerateLimit(previousLimit);
            capped = false;
        }
        if (!record && !adaptive) return;
        if (!active || game.level == null || game.isPaused() || game.screen != null) {
            if (game.level == null) distanceLimit = Integer.MAX_VALUE;
            if (start != 0) { frames.reset(); start = 0; slow = fast = 0; }
            return;
        }
        long now = System.nanoTime();
        if (start == 0) { start = last = now; if (record) gc = MossPerformance.gcTime(); return; }
        frames.record(now - last);
        last = now;
        long elapsed = now - start;
        if (elapsed < 10_000_000_000L) return;
        if (record) saveSample(game, elapsed);
        if (adaptive) adjust(game, frames.fps());
        start = now;
        frames.reset();
    }

    private static void saveSample(Minecraft game, long elapsed) {
        long nextGc = MossPerformance.gcTime();
        var data = MossPerformance.sample(nextGc - gc, elapsed);
        data.addProperty("fps", frames.fps());
        data.addProperty("low", frames.low());
        data.addProperty("entities", game.level.getEntityCount());
        data.addProperty("chunks", game.level.getChunkSource().getLoadedChunksCount());
        data.addProperty("distance", game.options.getEffectiveRenderDistance());
        data.addProperty("gpu", GL11.glGetString(GL11.GL_RENDERER));
        MossPerformance.write(game.gameDirectory.toPath().resolve("moss-client-performance.json"), data);
        gc = nextGc;
    }

    private static void adjust(Minecraft game, double fps) {
        int target = Math.min(60, game.getWindow().getFramerateLimit());
        slow = fps < target * 0.68 ? slow + 1 : 0;
        fast = fps > target * 0.93 ? fast + 1 : 0;
        int current = game.options.getEffectiveRenderDistance();
        if (slow >= 2 && current > 5) {
            distanceLimit = Math.max(5, current - 2);
            slow = fast = 0;
        } else if (fast >= 3 && distanceLimit != Integer.MAX_VALUE) {
            int next = distanceLimit + 1;
            distanceLimit = next >= game.options.renderDistance().get() ? Integer.MAX_VALUE : next;
            slow = fast = 0;
        }
    }
}
