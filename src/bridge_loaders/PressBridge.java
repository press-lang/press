import java.io.*;
import java.lang.reflect.*;
import java.net.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.*;

/** JSON-lines host bridge for Java and Kotlin libraries. */
public class PressBridge {
    static final class Parser {
        final String s;
        int p;
        Parser(String s) { this.s = s; }
        void ws() { while (p < s.length() && Character.isWhitespace(s.charAt(p))) p++; }
        Object parse() {
            ws();
            if (p >= s.length()) throw new RuntimeException("empty json");
            char c = s.charAt(p);
            if (c == '{') return object();
            if (c == '[') return array();
            if (c == '"') return string();
            if (s.startsWith("true", p)) { p += 4; return Boolean.TRUE; }
            if (s.startsWith("false", p)) { p += 5; return Boolean.FALSE; }
            if (s.startsWith("null", p)) { p += 4; return null; }
            return number();
        }
        Map<String, Object> object() {
            Map<String, Object> m = new LinkedHashMap<>();
            p++;
            ws();
            if (p < s.length() && s.charAt(p) == '}') { p++; return m; }
            while (true) {
                ws();
                String k = string();
                ws();
                if (p >= s.length() || s.charAt(p) != ':') throw new RuntimeException("expected :");
                p++;
                m.put(k, parse());
                ws();
                if (p >= s.length()) throw new RuntimeException("unterminated object");
                char c = s.charAt(p++);
                if (c == '}') return m;
                if (c != ',') throw new RuntimeException("expected ,");
            }
        }
        List<Object> array() {
            List<Object> a = new ArrayList<>();
            p++;
            ws();
            if (p < s.length() && s.charAt(p) == ']') { p++; return a; }
            while (true) {
                a.add(parse());
                ws();
                if (p >= s.length()) throw new RuntimeException("unterminated array");
                char c = s.charAt(p++);
                if (c == ']') return a;
                if (c != ',') throw new RuntimeException("expected ,");
            }
        }
        String string() {
            if (s.charAt(p) != '"') throw new RuntimeException("expected string");
            p++;
            StringBuilder b = new StringBuilder();
            while (p < s.length()) {
                char c = s.charAt(p++);
                if (c == '"') return b.toString();
                if (c != '\\') { b.append(c); continue; }
                if (p >= s.length()) break;
                char e = s.charAt(p++);
                switch (e) {
                    case '"': b.append('"'); break;
                    case '\\': b.append('\\'); break;
                    case '/': b.append('/'); break;
                    case 'b': b.append('\b'); break;
                    case 'f': b.append('\f'); break;
                    case 'n': b.append('\n'); break;
                    case 'r': b.append('\r'); break;
                    case 't': b.append('\t'); break;
                    case 'u':
                        if (p + 4 > s.length()) throw new RuntimeException("bad unicode");
                        b.append((char) Integer.parseInt(s.substring(p, p + 4), 16));
                        p += 4;
                        break;
                    default: throw new RuntimeException("bad escape");
                }
            }
            throw new RuntimeException("unterminated string");
        }
        Object number() {
            int start = p;
            while (p < s.length()) {
                char c = s.charAt(p);
                if ((c >= '0' && c <= '9') || c == '-' || c == '+' || c == '.' || c == 'e' || c == 'E') p++;
                else break;
            }
            if (p == start) throw new RuntimeException("bad value");
            return Double.parseDouble(s.substring(start, p));
        }
    }

    static void writeString(StringBuilder b, String v) {
        b.append('"');
        for (int i = 0; i < v.length(); i++) {
            char c = v.charAt(i);
            switch (c) {
                case '"': b.append("\\\""); break;
                case '\\': b.append("\\\\"); break;
                case '\n': b.append("\\n"); break;
                case '\r': b.append("\\r"); break;
                case '\t': b.append("\\t"); break;
                default:
                    if (c < 0x20) b.append(String.format("\\u%04x", (int) c));
                    else b.append(c);
            }
        }
        b.append('"');
    }

    static void writeJson(StringBuilder b, Object v) {
        if (v == null) { b.append("null"); return; }
        if (v instanceof Boolean) { b.append(v.toString()); return; }
        if (v instanceof Number) {
            double d = ((Number) v).doubleValue();
            if (Double.isNaN(d) || Double.isInfinite(d)) b.append("null");
            else if (v instanceof Integer || v instanceof Long || v instanceof Short || v instanceof Byte) b.append(v.toString());
            else if (d == Math.rint(d) && Math.abs(d) < 1e15) b.append(Long.toString((long) d));
            else b.append(Double.toString(d));
            return;
        }
        if (v instanceof CharSequence || v instanceof Character) { writeString(b, v.toString()); return; }
        if (v.getClass().isArray()) {
            int n = Array.getLength(v);
            b.append('[');
            for (int i = 0; i < n; i++) {
                if (i > 0) b.append(',');
                writeJson(b, Array.get(v, i));
            }
            b.append(']');
            return;
        }
        if (v instanceof Iterable) {
            b.append('[');
            boolean first = true;
            for (Object x : (Iterable<?>) v) {
                if (!first) b.append(',');
                first = false;
                writeJson(b, x);
            }
            b.append(']');
            return;
        }
        if (v instanceof Map) {
            b.append('{');
            boolean first = true;
            for (Map.Entry<?, ?> e : ((Map<?, ?>) v).entrySet()) {
                if (!first) b.append(',');
                first = false;
                writeString(b, String.valueOf(e.getKey()));
                b.append(':');
                writeJson(b, e.getValue());
            }
            b.append('}');
            return;
        }
        writeString(b, String.valueOf(v));
    }

    static List<URL> classpath(Path root) throws IOException {
        List<URL> urls = new ArrayList<>();
        urls.add(root.toUri().toURL());
        Files.walk(root, 8).forEach(p -> {
            String name = p.getFileName() == null ? "" : p.getFileName().toString();
            if (name.startsWith(".")) return;
            if (Files.isDirectory(p) && Files.exists(p.resolve("__init__.py"))) return;
            if (Files.isRegularFile(p) && name.endsWith(".jar")) {
                try { urls.add(p.toUri().toURL()); } catch (Exception ignored) {}
            }
        });
        return urls;
    }

    static String simpleName(String n) {
        int i = n.lastIndexOf('.');
        return i >= 0 ? n.substring(i + 1) : n;
    }

    static List<String> classCandidates(String library, String explicitClass, ClassLoader loader, Path root) {
        LinkedHashSet<String> out = new LinkedHashSet<>();
        LinkedHashSet<String> wanted = new LinkedHashSet<>();
        if (explicitClass != null && !explicitClass.isEmpty()) {
            wanted.add(simpleName(explicitClass).toLowerCase(Locale.ROOT));
        }
        if (library != null && !library.isEmpty()) {
            String[] parts = library.split("/");
            String artifact = parts.length >= 2 ? parts[parts.length - 2] : parts[0];
            wanted.add(simpleName(artifact.replace('-', '_')).toLowerCase(Locale.ROOT));
            wanted.add(simpleName(library.replace('-', '_')).toLowerCase(Locale.ROOT));
            out.add(library);
            out.add(library.replace('-', '_'));
            String camel = "";
            for (String part : artifact.split("[-_.]")) {
                if (!part.isEmpty()) camel += Character.toUpperCase(part.charAt(0)) + part.substring(1);
            }
            out.add(camel);
            out.add(artifact.substring(0, 1).toUpperCase() + artifact.substring(1));
        }
        try {
            Files.walk(root, 8).forEach(p -> {
                String name = p.getFileName() == null ? "" : p.getFileName().toString();
                if (name.startsWith(".")) return;
                if (Files.isRegularFile(p) && name.endsWith(".class")) {
                    String rel = root.relativize(p).toString().replace(File.separatorChar, '.');
                    rel = rel.substring(0, rel.length() - 6);
                    if (wanted.contains(simpleName(rel).toLowerCase(Locale.ROOT))) out.add(rel);
                } else if (Files.isRegularFile(p) && name.endsWith(".jar")) {
                    try (java.util.jar.JarFile jar = new java.util.jar.JarFile(p.toFile())) {
                        Enumeration<java.util.jar.JarEntry> en = jar.entries();
                        while (en.hasMoreElements()) {
                            String e = en.nextElement().getName();
                            if (!e.endsWith(".class")) continue;
                            String rel = e.substring(0, e.length() - 6).replace('/', '.');
                            if (rel.contains("$")) continue;
                            if (wanted.contains(simpleName(rel).toLowerCase(Locale.ROOT))) out.add(rel);
                        }
                    } catch (Exception ignored) {}
                }
            });
        } catch (Exception ignored) {}
        return new ArrayList<>(out);
    }

    static Object convert(Object v, Class<?> target) {
        if (v == null) {
            if (target.isPrimitive()) {
                if (target == boolean.class) return false;
                if (target == char.class) return '\0';
                return 0;
            }
            return null;
        }
        if (target == Object.class) return v;
        if (target == String.class || target == CharSequence.class) return v instanceof String ? v : String.valueOf(v);
        if (target == boolean.class || target == Boolean.class) return v instanceof Boolean ? v : Boolean.parseBoolean(String.valueOf(v));
        if (target == int.class || target == Integer.class) return ((Number) v).intValue();
        if (target == long.class || target == Long.class) return ((Number) v).longValue();
        if (target == short.class || target == Short.class) return ((Number) v).shortValue();
        if (target == byte.class || target == Byte.class) return ((Number) v).byteValue();
        if (target == float.class || target == Float.class) return ((Number) v).floatValue();
        if (target == double.class || target == Double.class) return ((Number) v).doubleValue();
        if (target == char.class || target == Character.class) {
            String s = String.valueOf(v);
            return s.isEmpty() ? '\0' : s.charAt(0);
        }
        if (target.isArray() && v instanceof List) {
            List<?> list = (List<?>) v;
            Class<?> comp = target.getComponentType();
            Object arr = Array.newInstance(comp, list.size());
            for (int i = 0; i < list.size(); i++) Array.set(arr, i, convert(list.get(i), comp));
            return arr;
        }
        if (List.class.isAssignableFrom(target) && v instanceof List) return v;
        if (Map.class.isAssignableFrom(target) && v instanceof Map) return v;
        if (target.isInstance(v)) return v;
        throw new RuntimeException("cannot convert argument to " + target.getName());
    }

    static Exception unwrap(Exception e) {
        if (e instanceof InvocationTargetException && e.getCause() instanceof Exception) {
            return (Exception) e.getCause();
        }
        return e;
    }

    static Object invoke(Class<?> cls, String method, List<Object> args, ClassLoader loader) throws Exception {
        Exception last = null;
        // Public static methods, trying every overload with the right arity.
        for (Method m : cls.getMethods()) {
            if (!m.getName().equals(method) || m.getParameterCount() != args.size()) continue;
            if (!Modifier.isStatic(m.getModifiers())) continue;
            try {
                Object[] converted = new Object[args.size()];
                Class<?>[] types = m.getParameterTypes();
                for (int i = 0; i < args.size(); i++) converted[i] = convert(args.get(i), types[i]);
                return m.invoke(null, converted);
            } catch (Exception e) {
                last = unwrap(e);
            }
        }
        // Kotlin object: ClassName.INSTANCE.method(...)
        try {
            Field inst = cls.getField("INSTANCE");
            Object obj = inst.get(null);
            for (Method m : cls.getMethods()) {
                if (!m.getName().equals(method) || m.getParameterCount() != args.size()) continue;
                if (Modifier.isStatic(m.getModifiers())) continue;
                try {
                    Object[] converted = new Object[args.size()];
                    Class<?>[] types = m.getParameterTypes();
                    for (int i = 0; i < args.size(); i++) converted[i] = convert(args.get(i), types[i]);
                    return m.invoke(obj, converted);
                } catch (Exception e) {
                    last = unwrap(e);
                }
            }
        } catch (Exception e) {
            if (last == null) last = unwrap(e);
        }
        // Instance method with a no-argument constructor.
        try {
            Constructor<?> ctor = cls.getDeclaredConstructor();
            ctor.setAccessible(true);
            Object obj = ctor.newInstance();
            for (Method m : cls.getMethods()) {
                if (!m.getName().equals(method) || m.getParameterCount() != args.size()) continue;
                try {
                    Object[] converted = new Object[args.size()];
                    Class<?>[] types = m.getParameterTypes();
                    for (int i = 0; i < args.size(); i++) converted[i] = convert(args.get(i), types[i]);
                    return m.invoke(obj, converted);
                } catch (Exception e) {
                    last = unwrap(e);
                }
            }
        } catch (Exception e) {
            if (last == null) last = unwrap(e);
        }
        if (last != null) throw last;
        throw new RuntimeException("cannot resolve " + method + " in " + cls.getName());
    }

    public static void main(String[] argv) throws Exception {
        Path root = Paths.get("").toAbsolutePath();
        URLClassLoader loader = new URLClassLoader(classpath(root).toArray(new URL[0]),
                Thread.currentThread().getContextClassLoader());
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        String line;
        while ((line = in.readLine()) != null) {
            line = line.trim();
            if (line.isEmpty()) continue;
            StringBuilder out = new StringBuilder();
            try {
                @SuppressWarnings("unchecked")
                Map<String, Object> req = (Map<String, Object>) new Parser(line).parse();
                String fn = String.valueOf(req.get("fn"));
                String library = req.get("library") == null ? null : String.valueOf(req.get("library"));
                @SuppressWarnings("unchecked")
                List<Object> args = req.get("args") instanceof List ? (List<Object>) req.get("args") : new ArrayList<>();
                String method = fn;
                String explicitClass = null;
                int dot = fn.lastIndexOf('.');
                if (dot > 0) {
                    explicitClass = fn.substring(0, dot);
                    method = fn.substring(dot + 1);
                }
                List<String> candidates = new ArrayList<>();
                if (explicitClass != null) {
                    candidates.add(explicitClass);
                    if (library != null && !library.isEmpty() && !explicitClass.contains(".")) {
                        candidates.add(library + "." + explicitClass);
                    }
                }
                candidates.addAll(classCandidates(library, explicitClass, loader, root));
                Object result = null;
                Exception last = null;
                for (String name : candidates) {
                    try {
                        Class<?> cls = Class.forName(name, true, loader);
                        result = invoke(cls, method, args, loader);
                        last = null;
                        break;
                    } catch (Exception e) {
                        last = e;
                    }
                }
                if (last != null) throw last;
                out.append("{\"ok\":true,\"value\":");
                writeJson(out, result);
                out.append('}');
            } catch (Throwable e) {
                Throwable cause = e instanceof InvocationTargetException && e.getCause() != null ? e.getCause() : e;
                out.append("{\"ok\":false,\"error\":");
                writeString(out, String.valueOf(cause.getMessage() == null ? cause.toString() : cause.getMessage()));
                out.append('}');
            }
            System.out.println(out);
            System.out.flush();
        }
    }
}
