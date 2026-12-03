package lume.core;

import java.lang.reflect.InvocationTargetException;
import java.util.List;

public final class LumeType {
    private final String name;
    private final String qualifiedName;
    private final LumeTypeKind kind;
    private final List<LumeField> fields;
    private final List<LumeMethod> methods;
    private final List<LumeUnionAlternative> alternatives;
    private final List<LumeAnnotation> annotations;
    private final List<LumeType> typeArguments;
    private final int parameterIndex;

    private LumeType(
            String name,
            String qualifiedName,
            LumeTypeKind kind,
            List<LumeField> fields,
            List<LumeMethod> methods,
            List<LumeUnionAlternative> alternatives,
            List<LumeAnnotation> annotations) {
        this(name, qualifiedName, kind, fields, methods, alternatives, annotations, List.of(), -1);
    }

    private LumeType(
            String name,
            String qualifiedName,
            LumeTypeKind kind,
            List<LumeField> fields,
            List<LumeMethod> methods,
            List<LumeUnionAlternative> alternatives,
            List<LumeAnnotation> annotations,
            List<LumeType> typeArguments,
            int parameterIndex) {
        this.name = name;
        this.qualifiedName = qualifiedName;
        this.kind = kind;
        this.fields = List.copyOf(fields);
        this.methods = List.copyOf(methods);
        this.alternatives = List.copyOf(alternatives);
        this.annotations = List.copyOf(annotations);
        this.typeArguments = List.copyOf(typeArguments);
        this.parameterIndex = parameterIndex;
    }

    public static LumeType primitive(String name) {
        return new LumeType(name, name, LumeTypeKind.Primitive, List.of(), List.of(), List.of(), List.of());
    }

    public static LumeType parameter(String name, int index) {
        return new LumeType(name, name, LumeTypeKind.Primitive, List.of(), List.of(), List.of(),
                List.of(), List.of(), index);
    }

    public static LumeType applied(LumeType base, LumeType... arguments) {
        return new LumeType(base.name, base.qualifiedName, base.kind, base.fields,
                base.methods, base.alternatives, base.annotations, List.of(arguments), -1);
    }

    public static LumeType tuple(LumeType... items) {
        return composite(LumeTypeKind.Tuple, List.of(), items);
    }

    public static LumeType function(LumeType... parametersAndReturn) {
        return composite(LumeTypeKind.Function, List.of(), parametersAndReturn);
    }

    public static LumeType anonymousShape(LumeField... fields) {
        return composite(LumeTypeKind.AnonymousShape, List.of(fields));
    }

    public static LumeType union(LumeType... alternatives) {
        var name = String.join(" | ", java.util.Arrays.stream(alternatives).map(LumeType::toString).toList());
        return applied(primitive(name), alternatives);
    }

    private static LumeType composite(LumeTypeKind kind, List<LumeField> fields, LumeType... arguments) {
        return new LumeType(null, null, kind, fields, List.of(), List.of(),
                List.of(), List.of(arguments), -1);
    }

    LumeType substitute(List<LumeType> arguments) {
        if (parameterIndex >= 0 && parameterIndex < arguments.size()) {
            return arguments.get(parameterIndex);
        }
        if (typeArguments.isEmpty()) {
            return this;
        }
        return applied(this, typeArguments.stream().map(type -> type.substitute(arguments))
                .toArray(LumeType[]::new));
    }

    public List<LumeType> typeArguments() {
        return typeArguments;
    }

    public static LumeType requireArgument(LumeType[] arguments, int index) {
        if (index >= arguments.length) {
            throw new LumePanic("Generic type metadata was not supplied by the Java caller");
        }
        return arguments[index];
    }

    public static LumeType classType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods) {
        return classType(name, qualifiedName, fields, methods, new LumeAnnotation[] {});
    }

    public static LumeType classType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Class,
                List.of(fields),
                List.of(methods),
                List.of(),
                List.of(annotations));
    }

    public static LumeType shapeType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods) {
        return shapeType(name, qualifiedName, fields, methods, new LumeAnnotation[] {});
    }

    public static LumeType shapeType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Shape,
                List.of(fields),
                List.of(methods),
                List.of(),
                List.of(annotations));
    }

    public static LumeType unionType(
            String name,
            String qualifiedName,
            LumeUnionAlternative[] alternatives,
            LumeMethod[] methods) {
        return unionType(name, qualifiedName, alternatives, methods, new LumeAnnotation[] {});
    }

    public static LumeType unionType(
            String name,
            String qualifiedName,
            LumeUnionAlternative[] alternatives,
            LumeMethod[] methods,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Union,
                List.of(),
                List.of(methods),
                List.of(alternatives),
                List.of(annotations));
    }

    public static LumeType interfaceType(String name, String qualifiedName, LumeMethod[] methods) {
        return interfaceType(name, qualifiedName, methods, new LumeAnnotation[] {});
    }

    public static LumeType interfaceType(
            String name,
            String qualifiedName,
            LumeMethod[] methods,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Interface,
                List.of(),
                List.of(methods),
                List.of(),
                List.of(annotations));
    }

    public static LumeType objectType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods) {
        return objectType(name, qualifiedName, fields, methods, new LumeAnnotation[] {});
    }

    public static LumeType objectType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeMethod[] methods,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Object,
                List.of(fields),
                List.of(methods),
                List.of(),
                List.of(annotations));
    }

    public static LumeType annotationType(String name, String qualifiedName, LumeField[] fields) {
        return annotationType(name, qualifiedName, fields, new LumeAnnotation[] {});
    }

    public static LumeType annotationType(
            String name,
            String qualifiedName,
            LumeField[] fields,
            LumeAnnotation[] annotations) {
        return new LumeType(
                name,
                qualifiedName,
                LumeTypeKind.Annotation,
                List.of(fields),
                List.of(),
                List.of(),
                List.of(annotations));
    }

    public Option<String> name() {
        return name == null || name.isEmpty() ? LumeRuntime.optionNone() : LumeRuntime.optionSome(name);
    }

    public Option<String> qualifiedName() {
        return qualifiedName == null || qualifiedName.isEmpty()
                ? LumeRuntime.optionNone()
                : LumeRuntime.optionSome(qualifiedName);
    }

    public LumeTypeKind kind() {
        return kind;
    }

    public Option<LumeType> asClass() {
        return kind == LumeTypeKind.Class ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public Option<LumeType> asShape() {
        return kind == LumeTypeKind.Shape ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public Option<LumeType> asUnion() {
        return kind == LumeTypeKind.Union ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public Option<LumeType> asInterface() {
        return kind == LumeTypeKind.Interface ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public Option<LumeType> asObject() {
        return kind == LumeTypeKind.Object ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public Option<LumeType> asAnnotation() {
        return kind == LumeTypeKind.Annotation ? LumeRuntime.optionSome(this) : LumeRuntime.optionNone();
    }

    public LumeVector<LumeField> fields() {
        return LumeVector.from(fields.stream().map(this::instantiateField).toList());
    }

    public LumeVector<LumeMethod> methods() {
        return LumeVector.from(methods);
    }

    public Option<LumeField> field(String name) {
        return fields.stream()
                .filter(field -> field.name().equals(name))
                .findFirst()
                .map(this::instantiateField)
                .map(LumeRuntime::optionSome)
                .orElseGet(LumeRuntime::optionNone);
    }

    private LumeField instantiateField(LumeField field) {
        return typeArguments.isEmpty() ? field : field.substitute(typeArguments);
    }

    public Option<LumeMethod> method(String name) {
        return methods.stream()
                .filter(method -> method.name().equals(name))
                .findFirst()
                .map(LumeRuntime::optionSome)
                .orElseGet(LumeRuntime::optionNone);
    }

    public <T> Result<T, ReflectionError> construct(Object... args) {
        if (kind == LumeTypeKind.Annotation) {
            return reflectionErr("cannot construct annotation " + typeLabel()
                    + ": annotations are metadata only and cannot be instantiated as values");
        }
        if (kind != LumeTypeKind.Class && kind != LumeTypeKind.Shape) {
            return reflectionErr("cannot construct " + typeLabel()
                    + ": only class and shape descriptors are constructible");
        }
        if (qualifiedName == null || qualifiedName.isBlank()) {
            return reflectionErr("cannot construct " + typeLabel() + ": type has no Java qualified name");
        }

        Class<?> targetClass;
        try {
            targetClass = Class.forName(qualifiedName);
        } catch (ClassNotFoundException err) {
            return reflectionErr("cannot construct " + typeLabel() + ": Java class '" + qualifiedName
                    + "' is not available");
        }

        var constructors = targetClass.getConstructors();
        boolean useEvidence = !typeArguments.isEmpty()
                && java.util.Arrays.stream(constructors)
                        .anyMatch(candidate -> takesTypeArguments(candidate.getParameterTypes(), args.length));
        var supplied = args;
        if (useEvidence) {
            supplied = new Object[args.length + 1];
            supplied[0] = typeArguments.toArray(LumeType[]::new);
            System.arraycopy(args, 0, supplied, 1, args.length);
        }
        ReflectionError lastError = null;
        for (var constructor : constructors) {
            var parameters = constructor.getParameterTypes();
            if (useEvidence
                    ? !takesTypeArguments(parameters, args.length)
                    : parameters.length != args.length) {
                continue;
            }
            try {
                @SuppressWarnings("unchecked")
                var value = (T) constructor.newInstance(convertArgs(parameters, supplied));
                return new Result.Ok<>(value);
            } catch (ReflectiveOperationException | RuntimeException err) {
                lastError = new ReflectionError("cannot construct " + typeLabel() + ": " + reflectionMessage(err));
            }
        }

        if (lastError != null) {
            return new Result.Err<>(lastError);
        }
        return reflectionErr("cannot construct " + typeLabel() + ": no public constructor accepts "
                + args.length + " arguments");
    }

    private static boolean takesTypeArguments(Class<?>[] parameters, int arity) {
        return parameters.length == arity + 1 && parameters[0] == LumeType[].class;
    }

    public LumeVector<LumeUnionAlternative> alternatives() {
        return LumeVector.from(alternatives);
    }

    public Option<LumeUnionAlternative> alternative(String name) {
        return alternatives.stream()
                .filter(alternative -> alternative.name().equals(name))
                .findFirst()
                .map(LumeRuntime::optionSome)
                .orElseGet(LumeRuntime::optionNone);
    }

    public Option<LumeAnnotation> annotation(LumeType annotationType) {
        return annotation(annotationName(annotationType));
    }

    public Boolean hasAnnotation(LumeType annotationType) {
        return annotation(annotationType).isDefined();
    }

    public Option<LumeAnnotation> annotation(String name) {
        return annotations.stream()
                .filter(annotation -> annotation.name().equals(name))
                .findFirst()
                .map(LumeRuntime::optionSome)
                .orElseGet(LumeRuntime::optionNone);
    }

    public Boolean hasAnnotation(String name) {
        return annotation(name).isDefined();
    }

    private static String annotationName(LumeType annotationType) {
        return (String) LumeRuntime.extractSuccessValue(annotationType.name());
    }

    private <T> Result<T, ReflectionError> reflectionErr(String message) {
        return new Result.Err<>(new ReflectionError(message));
    }

    private String typeLabel() {
        if (qualifiedName != null && !qualifiedName.isBlank()) {
            return qualifiedName;
        }
        if (name != null && !name.isBlank()) {
            return name;
        }
        return kind.toString();
    }

    private static Object[] convertArgs(Class<?>[] parameterTypes, Object[] args) {
        var out = new Object[args.length];
        for (int index = 0; index < args.length; index++) {
            out[index] = convertArg(parameterTypes[index], args[index]);
        }
        return out;
    }

    private static Object convertArg(Class<?> parameterType, Object value) {
        if (value == null || parameterType.isInstance(value)) {
            return value;
        }
        if ((parameterType == Long.class || parameterType == Long.TYPE) && value instanceof Number number) {
            return number.longValue();
        }
        if ((parameterType == Integer.class || parameterType == Integer.TYPE) && value instanceof Number number) {
            return number.intValue();
        }
        if ((parameterType == Double.class || parameterType == Double.TYPE) && value instanceof Number number) {
            return number.doubleValue();
        }
        if ((parameterType == Float.class || parameterType == Float.TYPE) && value instanceof Number number) {
            return number.floatValue();
        }
        if (parameterType == String.class) {
            return String.valueOf(value);
        }
        return value;
    }

    private static String reflectionMessage(Throwable err) {
        var cause = err instanceof InvocationTargetException invocation && invocation.getCause() != null
                ? invocation.getCause()
                : err;
        return cause.getMessage() == null ? cause.getClass().getSimpleName() : cause.getMessage();
    }

    public LumeType runtimeType() {
        return primitive("Type");
    }

    @Override
    public String toString() {
        return name == null || name.isEmpty() ? kind.toString() : name;
    }
}
