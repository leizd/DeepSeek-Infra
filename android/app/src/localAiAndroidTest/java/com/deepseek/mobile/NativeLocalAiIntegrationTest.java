package com.deepseek.mobile;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.Uri;
import android.os.SystemClock;
import android.util.Log;

import androidx.test.ext.junit.runners.AndroidJUnit4;
import androidx.test.platform.app.InstrumentationRegistry;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;
import org.junit.Test;
import org.junit.runner.RunWith;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.HttpURLConnection;
import java.net.Proxy;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.Locale;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertTrue;

/** Exercises the signed APK's model executables and files under the actual app UID. */
@RunWith(AndroidJUnit4.class)
public class NativeLocalAiIntegrationTest {
    private static final String[][] CORPUS = {
        {"subway.md", "東京の神田駅の窓口で地下鉄の一日乗車券を購入できます。", "Which station in the Japanese note sells day passes?"},
        {"fiber.md", "光纤通过全反射在纤芯内传输光信号。", "How are signals guided through an optical fiber?"},
        {"olives.md", "El riego de los olivos de Jaén se programa de madrugada para reducir la evaporación.", "When are the olive trees in Jaén watered?"},
    };

    @Test
    public void bundledModelsChatAndRetrieveWithConnectivityDisabled() throws Exception {
        Context context = InstrumentationRegistry.getInstrumentation().getTargetContext();
        assertOffline(context);
        NativeRuntime runtime = new NativeRuntime(context);
        try {
            String bearer = Uri.parse(runtime.start()).getQueryParameter("token");
            assertNotNull(bearer);
            awaitModelServers();
            JSONArray models = request("/v1/models", bearer, null, null).getJSONArray("data");
            String alias = "";
            for (int index = 0; index < models.length(); index++) {
                String candidate = models.getJSONObject(index).getString("id");
                if (candidate.startsWith("llama/")) {
                    alias = candidate;
                    break;
                }
            }
            assertTrue("Packaged GGUF model is unavailable", !alias.isEmpty());

            JSONArray documents = uploadCorpus(bearer);
            JSONArray queryCases = new JSONArray();
            for (int index = 0; index < CORPUS.length; index++) {
                JSONObject file = documents.getJSONObject(index);
                assertEquals(CORPUS[index][0], file.getString("name"));
                queryCases.put(new JSONObject().put("query", CORPUS[index][2])
                    .put("relevant", new JSONArray().put(file.getString("fileId"))));
            }
            JSONObject rag = post("/api/rag/reindex", bearer, new JSONObject().put("action", "rebuild"))
                .getJSONObject("localRag");
            assertTrue(rag.getBoolean("nativeIndexReady"));
            JSONObject retrieval = post("/api/rag/eval", bearer, new JSONObject().put("k", 1).put("cases", queryCases))
                .getJSONObject("eval");
            assertEquals(CORPUS.length, retrieval.getInt("cases"));
            assertTrue("Cross-language recall: " + retrieval, retrieval.getDouble("recallAtK") >= 2.0 / CORPUS.length);

            JSONObject chat = post("/api/chat", bearer, new JSONObject()
                .put("model", alias).put("localRagEnabled", true).put("stream", false)
                .put("temperature", 0).put("max_tokens", 80)
                .put("messages", new JSONArray().put(new JSONObject().put("role", "user")
                    .put("content", "Which station sells the Tokyo subway day pass in the Japanese passage? Reply with the station name only."))));
            assertEquals(alias, chat.getString("model"));
            JSONObject diagnostics = chat.getJSONObject("diagnostics");
            assertEquals("llama_server", diagnostics.getString("provider"));
            assertEquals(documents.getJSONObject(0).getString("fileId"), diagnostics.getJSONObject("localRag")
                .getJSONArray("sources").getJSONObject(0).getString("fileId"));
            String content = chat.getString("content");
            assertTrue("Chat omitted the station name: " + content,
                content.contains("神田") || content.toLowerCase(Locale.ROOT).contains("kanda"));
            assertOffline(context);
            Log.i("DeepSeekLocalAi", "GGUF chat and index verified on device, recall@1=" + retrieval.getDouble("recallAtK"));
        } finally {
            runtime.stop();
        }
    }

    private static void awaitModelServers() throws IOException {
        long deadline = SystemClock.elapsedRealtime() + 120_000;
        for (int port : new int[]{8081, 8082, 8083}) {
            int status;
            do {
                HttpURLConnection connection = (HttpURLConnection) new URL(
                    "http://127.0.0.1:" + port + "/health").openConnection(Proxy.NO_PROXY);
                connection.setInstanceFollowRedirects(false);
                connection.setConnectTimeout(1000);
                connection.setReadTimeout(1000);
                try {
                    status = connection.getResponseCode();
                } catch (IOException starting) {
                    status = -1;
                } finally {
                    connection.disconnect();
                }
                if (status != HttpURLConnection.HTTP_OK) SystemClock.sleep(250);
            } while (status != HttpURLConnection.HTTP_OK && SystemClock.elapsedRealtime() < deadline);
            assertEquals("llama-server readiness on loopback port " + port, HttpURLConnection.HTTP_OK, status);
        }
    }

    private static void assertOffline(Context context) {
        ConnectivityManager connectivity = context.getSystemService(ConnectivityManager.class);
        for (int attempt = 0; attempt < 30; attempt++) {
            Network network = connectivity.getActiveNetwork();
            NetworkCapabilities capabilities = network == null ? null : connectivity.getNetworkCapabilities(network);
            if (capabilities == null || !capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)) {
                return;
            }
            SystemClock.sleep(100);
        }
        throw new AssertionError("The device still has an active internet network");
    }

    private static JSONArray uploadCorpus(String bearer) throws Exception {
        String boundary = "native-android-gguf-corpus";
        StringBuilder multipart = new StringBuilder();
        for (String[] entry : CORPUS) {
            multipart.append("--").append(boundary)
                .append("\r\nContent-Disposition: form-data; name=\"files\"; filename=\"")
                .append(entry[0]).append("\"\r\nContent-Type: text/markdown\r\n\r\n")
                .append(entry[1]).append("\r\n");
        }
        multipart.append("--").append(boundary).append("--\r\n");
        JSONObject answer = request("/api/file-text", bearer,
            multipart.toString().getBytes(StandardCharsets.UTF_8), "multipart/form-data; boundary=" + boundary);
        assertEquals(0, answer.getJSONArray("errors").length());
        assertEquals(CORPUS.length, answer.getJSONArray("files").length());
        return answer.getJSONArray("files");
    }

    private static JSONObject post(String route, String bearer, JSONObject data) throws Exception {
        return request(route, bearer, data.toString().getBytes(StandardCharsets.UTF_8), "application/json");
    }

    private static JSONObject request(String route, String bearer, byte[] data, String contentType) throws Exception {
        HttpURLConnection connection = (HttpURLConnection) new URL(
            "http://127.0.0.1:" + NativeRuntime.SERVER_PORT + route).openConnection();
        connection.setConnectTimeout(2000);
        connection.setReadTimeout(90000);
        connection.setRequestProperty("Authorization", "Bearer " + bearer);
        try {
            if (data != null) {
                connection.setRequestMethod("POST");
                connection.setDoOutput(true);
                connection.setRequestProperty("Content-Type", contentType);
                try (OutputStream output = connection.getOutputStream()) {
                    output.write(data);
                }
            }
            int status = connection.getResponseCode();
            if (status != HttpURLConnection.HTTP_OK) {
                throw new AssertionError("HTTP " + route + " returned " + status + " (" + errorCode(connection) + ")");
            }
            try (InputStream input = connection.getInputStream(); ByteArrayOutputStream body = new ByteArrayOutputStream()) {
                byte[] buffer = new byte[8192];
                for (int count; (count = input.read(buffer)) != -1;) {
                    body.write(buffer, 0, count);
                }
                return new JSONObject(new String(body.toByteArray(), StandardCharsets.UTF_8));
            }
        } finally {
            connection.disconnect();
        }
    }

    private static String errorCode(HttpURLConnection connection) {
        try (InputStream error = connection.getErrorStream()) {
            if (error != null) {
                byte[] buffer = new byte[1024];
                int count = error.read(buffer);
                if (count > 0) {
                    return new JSONObject(new String(buffer, 0, count, StandardCharsets.UTF_8)).optString("code", "unknown");
                }
            }
        } catch (IOException | JSONException invalid) {
            return "unknown";
        }
        return "unknown";
    }
}
