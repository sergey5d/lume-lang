package lume.core;

import java.util.LinkedHashMap;
import java.util.Map;
import java.util.function.BiFunction;
import java.util.function.UnaryOperator;

public final class LumeMap<K, V> {
    private final LinkedHashMap<K, V> values;

    private LumeMap(LinkedHashMap<K, V> values) {
        this.values = values;
    }

    public static <K, V> LumeMap<K, V> empty() {
        return new LumeMap<>(new LinkedHashMap<>());
    }

    /** Builds a map from {@code Entry} shapes or anonymous {@code { key, value }} shapes. */
    @SuppressWarnings("unchecked")
    public static <K, V> LumeMap<K, V> fromEntries(Iterable<?> entries) {
        var map = new LinkedHashMap<K, V>();
        for (var entry : entries) {
            if (entry instanceof Entry<?, ?> typed) {
                map.put((K) typed.key(), (V) typed.value());
            } else if (entry instanceof LumeShape shape) {
                map.put((K) shape.get("key"), (V) shape.get("value"));
            } else {
                throw new IllegalArgumentException("map entries must be 'Entry' shapes");
            }
        }
        return new LumeMap<>(map);
    }

    /** The {@code Entry} shape for one mapping. */
    public static <K, V> Entry<K, V> entry(K key, V value) {
        return new Entry<>(key, value);
    }

    @SuppressWarnings("unchecked")
    public static <K, V> LumeMap<K, V> fromParts(Object... parts) {
        var map = new LinkedHashMap<K, V>();
        for (var part : parts) {
            if (part instanceof Entry<?, ?> entry) {
                map.put((K) entry.key(), (V) entry.value());
            } else if (part instanceof LumeShape entry) {
                map.put((K) entry.get("key"), (V) entry.get("value"));
            } else if (part instanceof LumeMap<?, ?> spread) {
                for (var entry : spread.values.entrySet()) {
                    map.put((K) entry.getKey(), (V) entry.getValue());
                }
            } else {
                throw new IllegalArgumentException("map construction expects entries or map spreads");
            }
        }
        return new LumeMap<>(map);
    }

    public LumeMap<K, V> put(K key, V value) {
        var copy = new LinkedHashMap<>(values);
        copy.put(key, value);
        return new LumeMap<>(copy);
    }

    public void set(K key, V value) {
        values.put(key, value);
    }

    public void update(K key, UnaryOperator<V> operation) {
        if (!values.containsKey(key)) {
            throw new LumePanic("map compound assignment requires an existing key");
        }
        values.put(key, operation.apply(values.get(key)));
    }

    public Option<V> get(K key) {
        if (!values.containsKey(key)) {
            return LumeRuntime.optionNone();
        }
        return LumeRuntime.optionSome(values.get(key));
    }

    public boolean contains(K key) {
        return values.containsKey(key);
    }

    public long size() {
        return values.size();
    }

    public boolean isEmpty() {
        return values.isEmpty();
    }

    public boolean nonEmpty() {
        return !values.isEmpty();
    }

    public void clear() {
        values.clear();
    }

    public LumeVector<Entry<K, V>> entries() {
        var entries = LumeVector.<Entry<K, V>>empty();
        for (var entry : values.entrySet()) {
            entries.add(new Entry<>(entry.getKey(), entry.getValue()));
        }
        return entries;
    }

    public LumeVector<K> keys() {
        return LumeVector.from(values.keySet());
    }

    public LumeVector<V> values() {
        return LumeVector.from(values.values());
    }

    public <X> LumeVector<X> flatMap(BiFunction<? super K, ? super V, ?> mapper) {
        var result = LumeVector.<X>empty();
        for (var entry : values.entrySet()) {
            result.addAll(mapper.apply(entry.getKey(), entry.getValue()));
        }
        return result;
    }

    public Map<K, V> asJava() {
        return Map.copyOf(values);
    }
}
