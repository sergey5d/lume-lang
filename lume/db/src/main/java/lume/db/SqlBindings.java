package lume.db;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;

import lume.core.LumeVector;
import lume.core.LumeMap;
import lume.core.LumeShape;
import lume.core.Option;

final class SqlBindings {
    private final List<Object> positional;
    private final Map<String, ?> named;

    private SqlBindings(List<Object> positional, Map<String, ?> named) {
        this.positional = Collections.unmodifiableList(new ArrayList<>(positional));
        this.named = named == null ? null : Collections.unmodifiableMap(named);
    }

    static SqlBindings empty() {
        return new SqlBindings(List.of(), null);
    }

    static SqlBindings from(Object... values) {
        if (values.length == 1) {
            return fromOne(values[0]);
        }
        return positional(Arrays.asList(values));
    }

    static SqlBindings from(Object first, Object... rest) {
        var values = new ArrayList<Object>(rest.length + 1);
        values.add(first);
        values.addAll(Arrays.asList(rest));
        return from(values.toArray());
    }

    List<Object> positional() {
        return positional;
    }

    Map<String, ?> named() {
        return named;
    }

    private static SqlBindings fromOne(Object value) {
        if (value instanceof LumeMap<?, ?> map) {
            return namedMap(map);
        }
        if (value instanceof LumeVector<?> list) {
            return positional(new ArrayList<>(list.asJava()));
        }
        if (value instanceof LumeShape shape) {
            return positional(nullableList(shape.values().toArray()));
        }
        return positional(nullableList(value));
    }

    private static SqlBindings positional(List<Object> values) {
        var out = new ArrayList<Object>(values.size());
        for (var value : values) {
            out.add(unwrap(value));
        }
        return new SqlBindings(out, null);
    }

    private static SqlBindings namedMap(LumeMap<?, ?> map) {
        var out = new java.util.LinkedHashMap<String, Object>();
        for (var entry : map.asJava().entrySet()) {
            var key = entry.getKey();
            if (!(key instanceof String name)) {
                throw new IllegalArgumentException("named SQL bind keys must be Str");
            }
            out.put(name, unwrap(entry.getValue()));
        }
        return new SqlBindings(List.of(), out);
    }

    private static List<Object> nullableList(Object... values) {
        var out = new ArrayList<Object>(values.length);
        for (var value : values) {
            out.add(unwrap(value));
        }
        return out;
    }

    private static Object unwrap(Object value) {
        if (value instanceof Option.Some<?> some) {
            return some.value();
        }
        if (value instanceof Option.None<?>) {
            return null;
        }
        return value;
    }
}
