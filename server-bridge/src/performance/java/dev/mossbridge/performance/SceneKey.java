package dev.mossbridge.performance;

import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.util.HexFormat;

// Only the digest enters the sample. A mixed session cannot qualify for comparison.
final class SceneKey {
    private String first;
    private boolean mixed;

    static String digest(String... fields) {
        try {
            var sha = MessageDigest.getInstance("SHA-256");
            for (String field : fields) {
                sha.update(field.getBytes(StandardCharsets.UTF_8));
                sha.update((byte) 0);
            }
            return HexFormat.of().formatHex(sha.digest());
        } catch (NoSuchAlgorithmException impossible) {
            throw new IllegalStateException(impossible);
        }
    }

    void observe(String value) {
        if (value.isEmpty()) mixed = true;
        else if (first == null) first = value;
        else if (!first.equals(value)) mixed = true;
    }

    String stable() {
        return mixed || first == null ? "" : first;
    }

    static int limit(String scene, String target, int original, int cap) {
        return !scene.isEmpty() && scene.equals(target) && cap >= 6 && original == cap + 2
            ? cap : Integer.MAX_VALUE;
    }
}
