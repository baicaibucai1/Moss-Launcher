package dev.mossbridge.performance;

import com.google.gson.JsonArray;
import java.lang.management.ManagementFactory;
import java.lang.management.ThreadMXBean;
import net.minecraft.client.Minecraft;
import net.minecraft.client.gui.screens.TitleScreen;
import net.neoforged.fml.ModList;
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
    private static final FrameWindow session = new FrameWindow();
    private static final DistanceGovernor governor = new DistanceGovernor();
    private static final ThreadMXBean threads = ManagementFactory.getThreadMXBean();
    private static int previousLimit, windows, pressure, cpuHot, gpuHot, gpuWindows, cpuWindows, slowWindows;
    private static int startChunks, chunkSpikes, peakHeap, worstAt, worstChunks, worstEntities;
    private static long startCpu, totalGc, titleMs;
    private static double gpuSum;
    private static int gpuFrames;
    private static JsonArray mods;
    private static boolean capped;
    private static final SceneKey scenes = new SceneKey();
    private static final String targetScene = System.getProperty("moss.trialScene", "");
    private static final int targetDistance = Integer.getInteger("moss.trialDistance", 0);
    private static long sceneAt;
    private static String renderer;
    private static int lastLevel;

    private static String scene(Minecraft game) {
        if (game.player == null || game.level == null) return "";
        var server = game.getSingleplayerServer();
        var remote = game.getCurrentServer();
        String world;
        if (server != null) world = "local:" + server.getWorldPath(net.minecraft.world.level.storage.LevelResource.ROOT).normalize();
        else if (remote != null) world = "remote:" + remote.ip;
        else return "";
        var options = game.options;
        var window = game.getWindow();
        if (renderer == null) renderer = GL11.glGetString(GL11.GL_RENDERER);
        if (renderer == null) return "";
        return SceneKey.digest(world, game.level.dimension().location().toString(),
            renderer, Long.toString(Runtime.getRuntime().maxMemory()),
            Integer.toString(Math.floorDiv(game.player.getBlockX(), 256)),
            Integer.toString(Math.floorDiv(game.player.getBlockZ(), 256)),
            window.getWidth() + "x" + window.getHeight(),
            options.renderDistance().get().toString(), options.simulationDistance().get().toString(),
            options.graphicsMode().get().toString(), options.particles().get().toString(),
            options.entityShadows().get().toString(), options.enableVsync().get().toString(),
            options.fov().get().toString(), Integer.toString(window.getFramerateLimit()),
            game.getResourcePackRepository().getSelectedIds().toString());
    }

    static void register() {
        if (record || adaptive || limitBackground) NeoForge.EVENT_BUS.addListener(ClientMetrics::frame);
    }

    private static void frame(RenderFrameEvent.Post event) {
        var game = Minecraft.getInstance();
        var window = game.getWindow();
        if (record && titleMs == 0 && game.screen instanceof TitleScreen && game.getOverlay() == null)
            titleMs = ManagementFactory.getRuntimeMXBean().getUptime();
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
            if (game.level == null) { distanceLimit = Integer.MAX_VALUE; lastLevel = 0; }
            governor.pause(game.level == null);
            if (start != 0) { frames.reset(); start = 0; }
            return;
        }
        long now = System.nanoTime();
        int level = System.identityHashCode(game.level);
        if (record && (start == 0 || lastLevel != level || now - sceneAt >= 2_000_000_000L)) {
            if (lastLevel != level) { frames.reset(); start = 0; }
            lastLevel = level;
            sceneAt = now;
            String current = scene(game);
            scenes.observe(current);
            if (!adaptive && !targetScene.isEmpty()) {
                distanceLimit = SceneKey.limit(current, targetScene, game.options.renderDistance().get(), targetDistance);
            }
        }
        if (start == 0) {
            start = last = now;
            gc = MossPerformance.gcTime();
            if (record) {
                startCpu = threadTime();
                startChunks = game.level.getChunkSource().getLoadedChunksCount();
                gpuSum = 0;
                gpuFrames = 0;
            }
            return;
        }
        frames.record(now - last);
        last = now;
        // Reuse Minecraft's existing timer query when available. No synchronous GPU readback.
        if (record) {
            double load = game.getGpuUtilization();
            if (load > 0 && Double.isFinite(load)) { gpuSum += load; gpuFrames++; }
        }
        long elapsed = now - start;
        if (elapsed < 10_000_000_000L) return;
        long nextGc = MossPerformance.gcTime();
        long gcMs = Math.max(0, nextGc - gc);
        boolean gcBound = gcMs > elapsed / 20_000_000L;
        int cap = window.getFramerateLimit();
        int distance = game.options.getEffectiveRenderDistance();
        if (adaptive) {
            governor.update(cap, distance, game.options.renderDistance().get(), frames.fps(), frames.low(), gcBound);
            distanceLimit = governor.limit;
        }
        if (record) saveSample(game, elapsed, gcMs, gcBound, distance, cap);
        start = now;
        gc = nextGc;
        if (record) {
            startCpu = threadTime();
            startChunks = game.level.getChunkSource().getLoadedChunksCount();
            gpuSum = 0;
            gpuFrames = 0;
        }
        frames.reset();
    }

    private static long threadTime() {
        return threads.isCurrentThreadCpuTimeSupported() && threads.isThreadCpuTimeEnabled()
            ? threads.getCurrentThreadCpuTime() : -1;
    }

    private static void saveSample(Minecraft game, long elapsed, long gcMs, boolean gcBound, int distance, int cap) {
        long endCpu = threadTime();
        int chunks = game.level.getChunkSource().getLoadedChunksCount();
        int entities = game.level.getEntityCount();
        var data = MossPerformance.sample(gcMs, elapsed);
        data.addProperty("fps", frames.fps());
        data.addProperty("low", frames.low());
        data.addProperty("entities", entities);
        data.addProperty("chunks", chunks);
        data.addProperty("distance", distance);
        data.addProperty("gpu", renderer);
        data.addProperty("scene", scenes.stable());
        data.addProperty("configuredDistance", game.options.renderDistance().get());
        data.addProperty("trialDistance", !adaptive && distanceLimit != Integer.MAX_VALUE ? distanceLimit : 0);
        int used = data.get("heapMb").getAsInt();
        if (gcBound && used * 10L >= data.get("maxHeapMb").getAsLong() * 8) pressure++;
        peakHeap = Math.max(peakHeap, used);
        totalGc += gcMs;
        windows++;
        int target = cap > 0 ? Math.min(60, cap) : 60;
        boolean slow = frames.fps() < target * 0.85 || frames.low() < target * 0.45;
        if (slow) slowWindows++;
        if (slow && Math.abs(chunks - startChunks) >= 32) chunkSpikes++;
        if (startCpu >= 0 && endCpu >= startCpu) {
            cpuWindows++;
            if (slow && endCpu - startCpu >= elapsed * 0.85) cpuHot++;
        }
        if (gpuFrames > 0 && gpuFrames * 2 >= frames.count()) {
            gpuWindows++;
            if (slow && gpuSum / gpuFrames >= 90) gpuHot++;
        }
        if (frames.worstMs() > session.worstMs()) {
            worstAt = windows;
            worstChunks = chunks;
            worstEntities = entities;
        }
        session.merge(frames);
        var stats = new com.google.gson.JsonObject();
        stats.addProperty("windows", windows);
        stats.addProperty("activeMs", session.millis());
        stats.addProperty("fps", session.fps());
        stats.addProperty("low", session.low());
        stats.addProperty("p99", session.p99());
        stats.addProperty("stalls", session.stalls());
        stats.addProperty("worstMs", session.worstMs());
        stats.addProperty("worstAt", worstAt);
        stats.addProperty("worstChunks", worstChunks);
        stats.addProperty("worstEntities", worstEntities);
        stats.addProperty("gcMs", totalGc);
        stats.addProperty("peakHeap", peakHeap);
        stats.addProperty("pressure", pressure);
        stats.addProperty("slow", slowWindows);
        stats.addProperty("cpuHot", cpuHot);
        stats.addProperty("gpuHot", gpuHot);
        stats.addProperty("cpuWindows", cpuWindows);
        stats.addProperty("gpuWindows", gpuWindows);
        stats.addProperty("chunkSpikes", chunkSpikes);
        stats.addProperty("reductions", governor.reductions);
        stats.addProperty("recoveries", governor.recoveries);
        stats.addProperty("titleMs", titleMs);
        if (mods == null) {
            mods = new JsonArray();
            ModList.get().getMods().stream()
                .map(info -> info.getModId() + "@" + info.getVersion())
                .filter(entry -> entry.length() <= 96 && entry.chars().allMatch(c -> c >= 32 && c <= 126))
                .sorted().limit(512).forEach(mods::add);
        }
        stats.add("mods", mods);
        data.add("summary", stats);
        MossPerformance.write(game.gameDirectory.toPath().resolve("moss-client-performance.json"), data);
    }
}
