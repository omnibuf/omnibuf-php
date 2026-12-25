<?php

declare(strict_types=1);

namespace OmniBuf\Codegen;

use Google\Protobuf\Internal\DescriptorProto;
use Google\Protobuf\Internal\Edition;
use Google\Protobuf\Internal\EnumDescriptorProto;
use Google\Protobuf\Internal\EnumValueDescriptorProto;
use Google\Protobuf\Internal\FeatureSet\EnumType;
use Google\Protobuf\Internal\FeatureSet\FieldPresence;
use Google\Protobuf\Internal\FeatureSet\Utf8Validation;
use Google\Protobuf\Internal\FieldDescriptorProto;
use Google\Protobuf\Internal\FieldDescriptorProto\Label;
use Google\Protobuf\Internal\FieldDescriptorProto\Type;
use Google\Protobuf\Internal\FileDescriptorProto;
use Google\Protobuf\Internal\OneofDescriptorProto;
use OmniBuf\UInt64;

/**
 * Protobuf Editions (2023, 2024, 2026) feature inheritance resolver and validator.
 *
 * Shared by both the Tier 1 protoc plugin (`Generator`) and the Tier 2 reflection
 * adapter (`ProtobufCodec`).
 */
final class EditionResolver
{
    public const int MIN_EDITION = Edition::EDITION_2023;
    public const int MAX_EDITION = Edition::EDITION_2026;

    /** @var array<int, true> */
    private const array SUPPORTED_EDITIONS = [
        Edition::EDITION_2023 => true,
        Edition::EDITION_2024 => true,
        Edition::EDITION_2026 => true,
    ];

    /** @var array<string, true> */
    private const array OPTION_EXTENDEES = [
        '.google.protobuf.FileOptions' => true,
        '.google.protobuf.MessageOptions' => true,
        '.google.protobuf.FieldOptions' => true,
        '.google.protobuf.OneofOptions' => true,
        '.google.protobuf.EnumOptions' => true,
        '.google.protobuf.EnumValueOptions' => true,
        '.google.protobuf.ExtensionRangeOptions' => true,
        '.google.protobuf.ServiceOptions' => true,
        '.google.protobuf.MethodOptions' => true,
        '.google.protobuf.FeatureSet' => true,
    ];

    /**
     * Resolves file-level features for a `FileDescriptorProto`.
     *
     * When `$strict` is true, rejects unsupported editions and unsupported syntaxes.
     */
    public static function resolveFileFeatures(FileDescriptorProto $file, bool $strict = true): ResolvedFeatures
    {
        $syntax = (string) $file->getSyntax();
        $hasEdition = $file->hasEdition();
        $edition = (int) $file->getEdition();
        $fileName = (string) $file->getName();

        if ($syntax === 'proto3' && (!$hasEdition || $edition === Edition::EDITION_PROTO3)) {
            return ResolvedFeatures::forLegacy(false);
        }

        if (($syntax === '' || $syntax === 'proto2') && (!$hasEdition || $edition === Edition::EDITION_PROTO2)) {
            return ResolvedFeatures::forLegacy(true);
        }

        if ($syntax === 'editions' || $hasEdition) {
            if (!isset(self::SUPPORTED_EDITIONS[$edition])) {
                if ($strict) {
                    throw new \RuntimeException(
                        "omnibuf: unsupported protobuf edition {$edition} in '{$fileName}'; "
                        . 'supported editions are 2023 (1000), 2024 (1001), and 2026 (1002)',
                    );
                }
                return ResolvedFeatures::forEdition($edition)->merge($file->getOptions()?->getFeatures());
            }

            return ResolvedFeatures::forEdition($edition)->merge($file->getOptions()?->getFeatures());
        }

        if ($strict) {
            throw new \RuntimeException("omnibuf: unsupported protobuf syntax '{$syntax}' in '{$fileName}'");
        }

        return ResolvedFeatures::forLegacy(false);
    }

    /**
     * Indexes all enums (top-level and nested) across a set of `FileDescriptorProto`s
     * so cross-file closed-enum and enum-default checks resolve accurately.
     *
     * @param iterable<FileDescriptorProto> $files
     * @return array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}>
     */
    public static function indexEnums(iterable $files): array
    {
        $index = [];
        foreach ($files as $file) {
            $fileFeatures = self::resolveFileFeatures($file, false);
            $pkg = (string) $file->getPackage();
            $scope = $pkg !== '' ? ".{$pkg}" : '';
            foreach ($file->getEnumType() as $enum) {
                /** @var EnumDescriptorProto $enum */
                self::recordEnum($enum, $scope, $fileFeatures, $index);
            }
            foreach ($file->getMessageType() as $msg) {
                /** @var DescriptorProto $msg */
                self::indexMessageEnums($msg, $scope, $fileFeatures, $index);
            }
        }
        return $index;
    }

    /**
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $index
     */
    private static function indexMessageEnums(
        DescriptorProto $msg,
        string $scope,
        ResolvedFeatures $parentFeatures,
        array &$index,
    ): void {
        $msgFeatures = $parentFeatures->merge($msg->getOptions()?->getFeatures());
        $full = "{$scope}." . (string) $msg->getName();
        foreach ($msg->getEnumType() as $enum) {
            /** @var EnumDescriptorProto $enum */
            self::recordEnum($enum, $full, $msgFeatures, $index);
        }
        foreach ($msg->getNestedType() as $nested) {
            /** @var DescriptorProto $nested */
            self::indexMessageEnums($nested, $full, $msgFeatures, $index);
        }
    }

    /**
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $index
     */
    private static function recordEnum(
        EnumDescriptorProto $enum,
        string $scope,
        ResolvedFeatures $parentFeatures,
        array &$index,
    ): void {
        $resolved = $parentFeatures->merge($enum->getOptions()?->getFeatures());
        $full = "{$scope}." . (string) $enum->getName();
        $valuesByName = [];
        $firstValue = null;
        foreach ($enum->getValue() as $v) {
            /** @var EnumValueDescriptorProto $v */
            $num = (((int) $v->getNumber()) << 32) >> 32;
            $firstValue ??= $num;
            $valuesByName[(string) $v->getName()] = $num;
        }
        $index[$full] = [
            'isClosed' => $resolved->enumType === EnumType::CLOSED,
            'firstValue' => $firstValue ?? 0,
            'valuesByName' => $valuesByName,
        ];
    }

    /**
     * Validates a `FileDescriptorProto` against OmniBuf's Editions 2023/2024/2026 rules
     * (and legacy `TYPE_GROUP` / `LABEL_REQUIRED` checks).
     *
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $enumIndex
     */
    public static function validateFile(FileDescriptorProto $file, array $enumIndex): ResolvedFeatures
    {
        $fileFeatures = self::resolveFileFeatures($file, true);
        $fileName = (string) $file->getName();
        $pkg = (string) $file->getPackage();
        $scope = $pkg !== '' ? ".{$pkg}" : '';

        if ($fileFeatures->isEditions) {
            foreach ($file->getExtension() as $ext) {
                /** @var FieldDescriptorProto $ext */
                self::validateExtension($ext, $fileName);
            }
        }

        foreach ($file->getMessageType() as $msg) {
            /** @var DescriptorProto $msg */
            self::validateMessage($msg, $scope, $fileFeatures, $enumIndex, $fileName);
        }

        return $fileFeatures;
    }

    /**
     * Validates a single message (and its nested types, extensions, extension ranges, and fields).
     *
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $enumIndex
     */
    public static function validateMessage(
        DescriptorProto $msg,
        string $scope,
        ResolvedFeatures $parentFeatures,
        array $enumIndex,
        string $fileName = '',
    ): ResolvedFeatures {
        $msgFeatures = $parentFeatures->merge($msg->getOptions()?->getFeatures());
        $full = "{$scope}." . (string) $msg->getName();
        $displayMsg = ltrim($full, '.');

        if ($msgFeatures->isEditions) {
            foreach ($msg->getExtensionRange() as $_) {
                $ctx = $displayMsg !== '' ? $displayMsg : $fileName;
                throw new \RuntimeException(
                    "omnibuf: extension ranges in '{$ctx}' are not supported in Editions",
                );
            }
            foreach ($msg->getExtension() as $ext) {
                /** @var FieldDescriptorProto $ext */
                self::validateExtension($ext, $displayMsg !== '' ? $displayMsg : $fileName);
            }
        }

        /** @var array<string, DescriptorProto> $mapEntries */
        $mapEntries = [];
        foreach ($msg->getNestedType() as $nested) {
            /** @var DescriptorProto $nested */
            $nestedFull = "{$full}." . (string) $nested->getName();
            if ($nested->getOptions()?->getMapEntry()) {
                $mapEntries[$nestedFull] = $nested;
            }
            self::validateMessage($nested, $full, $msgFeatures, $enumIndex, $fileName);
        }

        /** @var list<OneofDescriptorProto> $oneofs */
        $oneofs = [];
        foreach ($msg->getOneofDecl() as $od) {
            /** @var OneofDescriptorProto $od */
            $oneofs[] = $od;
        }

        foreach ($msg->getField() as $f) {
            /** @var FieldDescriptorProto $f */
            $fieldFeatures = self::resolveFieldFeatures($f, $msgFeatures, $oneofs);
            $fieldPath = "{$displayMsg}." . (string) $f->getName();
            $type = (int) $f->getType();

            if ($type === Type::TYPE_GROUP && !$fieldFeatures->isEditions) {
                throw new \RuntimeException(
                    "omnibuf: legacy proto2 group field '{$fieldPath}' is not supported; "
                    . 'use Protobuf Editions with features.message_encoding = DELIMITED or a regular message',
                );
            }

            if ((int) $f->getLabel() === Label::LABEL_REQUIRED || $fieldFeatures->fieldPresence === FieldPresence::LEGACY_REQUIRED) {
                throw new \RuntimeException(
                    "omnibuf: field '{$fieldPath}' uses unsupported field_presence = LEGACY_REQUIRED",
                );
            }

            if (!$fieldFeatures->isEditions) {
                continue;
            }

            if ($type === Type::TYPE_STRING && $fieldFeatures->utf8Validation === Utf8Validation::NONE) {
                throw new \RuntimeException(
                    "omnibuf: string field '{$fieldPath}' uses unsupported utf8_validation = NONE; "
                    . 'OmniBuf requires strict UTF-8 validation',
                );
            }

            if ((int) $f->getLabel() !== Label::LABEL_REPEATED && !self::isMessageType($type, true) && $f->hasDefaultValue()) {
                self::resolveFieldDefault($f, $enumIndex);
            }

            // Also propagate field-level features onto synthetic map entry fields (e.g. map<string, ...> [features.utf8_validation = NONE])
            if ($type === Type::TYPE_MESSAGE && (int) $f->getLabel() === Label::LABEL_REPEATED) {
                $entryKey = self::normalizeTypeName((string) $f->getTypeName());
                if (isset($mapEntries[$entryKey])) {
                    $entryMsg = $mapEntries[$entryKey];
                    $entryFeatures = $fieldFeatures->merge($entryMsg->getOptions()?->getFeatures());
                    foreach ($entryMsg->getField() as $entryField) {
                        /** @var FieldDescriptorProto $entryField */
                        $efFeatures = $entryFeatures->merge($entryField->getOptions()?->getFeatures());
                        $efType = (int) $entryField->getType();
                        if ($efType === Type::TYPE_STRING && $efFeatures->utf8Validation === Utf8Validation::NONE) {
                            throw new \RuntimeException(
                                "omnibuf: map string field '{$fieldPath}' uses unsupported utf8_validation = NONE; "
                                . 'OmniBuf requires strict UTF-8 validation',
                            );
                        }
                    }
                }
            }
        }

        return $msgFeatures;
    }

    /**
     * Resolves effective features for a field, inheriting through any real containing oneof.
     *
     * @param list<OneofDescriptorProto> $oneofs
     */
    public static function resolveFieldFeatures(
        FieldDescriptorProto $field,
        ResolvedFeatures $msgFeatures,
        array $oneofs,
    ): ResolvedFeatures {
        $features = $msgFeatures;
        if ($field->hasOneofIndex() && !$field->getProto3Optional()) {
            $idx = (int) $field->getOneofIndex();
            if (isset($oneofs[$idx])) {
                $features = $features->merge($oneofs[$idx]->getOptions()?->getFeatures());
            }
        }
        return $features->merge($field->getOptions()?->getFeatures());
    }

    /**
     * Returns true if a singular scalar or enum field tracks explicit presence.
     */
    public static function fieldHasExplicitPresence(
        FieldDescriptorProto $field,
        ResolvedFeatures $fieldFeatures,
    ): bool {
        if ((int) $field->getLabel() === Label::LABEL_REPEATED) {
            return false;
        }
        if ($field->hasOneofIndex()) {
            return true;
        }
        if ($field->getProto3Optional()) {
            return true;
        }
        return $fieldFeatures->isEditions && $fieldFeatures->fieldPresence === FieldPresence::EXPLICIT;
    }

    public static function isMessageType(int $protoType, bool $isEditions): bool
    {
        return $protoType === Type::TYPE_MESSAGE || ($isEditions && $protoType === Type::TYPE_GROUP);
    }

    public static function normalizeTypeName(string $name): string
    {
        return $name !== '' && $name[0] !== '.' ? ".{$name}" : $name;
    }

    /**
     * Resolves the effective PHP default value for a singular scalar or enum field,
     * honoring explicit `[default = ...]` options (including `-0.0`, `inf`, `-inf`, `nan`,
     * UTF-8 strings, C-escaped bytes, and enum names) and closed-enum first-enumerator defaults.
     *
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $enumIndex
     */
    public static function resolveFieldDefault(FieldDescriptorProto $field, array $enumIndex): int|float|bool|string
    {
        $type = (int) $field->getType();
        $hasDefault = $field->hasDefaultValue();
        $raw = $hasDefault ? (string) $field->getDefaultValue() : '';

        return match ($type) {
            Type::TYPE_BOOL => $hasDefault ? self::parseBoolDefault($raw) : false,
            Type::TYPE_INT32, Type::TYPE_SINT32, Type::TYPE_SFIXED32 => $hasDefault
                ? ((self::parseSignedIntDefault($raw) << 32) >> 32)
                : 0,
            Type::TYPE_UINT32, Type::TYPE_FIXED32 => $hasDefault
                ? (self::parseUnsigned32Default($raw) & 0xFFFFFFFF)
                : 0,
            Type::TYPE_INT64, Type::TYPE_SINT64, Type::TYPE_SFIXED64 => $hasDefault
                ? self::parseSignedIntDefault($raw)
                : 0,
            Type::TYPE_UINT64, Type::TYPE_FIXED64 => $hasDefault
                ? UInt64::fromDecimalString(trim($raw))
                : 0,
            Type::TYPE_FLOAT => $hasDefault ? self::parseFloatDefault($raw, true) : 0.0,
            Type::TYPE_DOUBLE => $hasDefault ? self::parseFloatDefault($raw, false) : 0.0,
            Type::TYPE_STRING => $hasDefault ? $raw : '',
            Type::TYPE_BYTES => $hasDefault ? self::unescapeProtoBytes($raw) : '',
            Type::TYPE_ENUM => self::resolveEnumDefault($field, $hasDefault, $raw, $enumIndex),
            default => 0,
        };
    }

    /**
     * Decodes a Protobuf C-escaped `bytes` default string into raw binary bytes.
     */
    public static function unescapeProtoBytes(string $escaped): string
    {
        $out = '';
        $len = \strlen($escaped);
        for ($i = 0; $i < $len; $i++) {
            $ch = $escaped[$i];
            if ($ch !== '\\' || $i + 1 >= $len) {
                $out .= $ch;
                continue;
            }
            $next = $escaped[++$i];
            switch ($next) {
                case 'a':
                    $out .= "\x07";
                    break;
                case 'b':
                    $out .= "\x08";
                    break;
                case 'f':
                    $out .= "\x0c";
                    break;
                case 'n':
                    $out .= "\n";
                    break;
                case 'r':
                    $out .= "\r";
                    break;
                case 't':
                    $out .= "\t";
                    break;
                case 'v':
                    $out .= "\x0b";
                    break;
                case '\\':
                    $out .= '\\';
                    break;
                case '?':
                    $out .= '?';
                    break;
                case "'":
                    $out .= "'";
                    break;
                case '"':
                    $out .= '"';
                    break;
                case 'x':
                case 'X':
                    $hex = '';
                    for ($k = 0; $k < 2 && $i + 1 < $len && ctype_xdigit($escaped[$i + 1]); $k++) {
                        $hex .= $escaped[++$i];
                    }
                    if ($hex === '') {
                        throw new \RuntimeException("omnibuf: invalid hex escape in bytes default '{$escaped}'");
                    }
                    $out .= \chr(((int) hexdec($hex)) & 0xFF);
                    break;
                case 'u':
                case 'U':
                    $digits = $next === 'u' ? 4 : 8;
                    if ($i + $digits >= $len) {
                        throw new \RuntimeException("omnibuf: truncated unicode escape in bytes default '{$escaped}'");
                    }
                    $hex = substr($escaped, $i + 1, $digits);
                    if (!ctype_xdigit($hex)) {
                        throw new \RuntimeException("omnibuf: invalid unicode escape in bytes default '{$escaped}'");
                    }
                    $i += $digits;
                    $out .= self::encodeUtf8Codepoint((int) hexdec($hex));
                    break;
                default:
                    if ($next >= '0' && $next <= '7') {
                        $oct = $next;
                        for ($k = 0; $k < 2 && $i + 1 < $len && $escaped[$i + 1] >= '0' && $escaped[$i + 1] <= '7'; $k++) {
                            $oct .= $escaped[++$i];
                        }
                        $out .= \chr(((int) octdec($oct)) & 0xFF);
                    } else {
                        $out .= $next;
                    }
                    break;
            }
        }
        return $out;
    }

    private static function encodeUtf8Codepoint(int $cp): string
    {
        if ($cp < 0 || $cp > 0x10FFFF || ($cp >= 0xD800 && $cp <= 0xDFFF)) {
            throw new \RuntimeException("omnibuf: invalid unicode codepoint U+" . strtoupper(dechex($cp)));
        }
        if ($cp <= 0x7F) {
            return \chr($cp);
        }
        if ($cp <= 0x7FF) {
            return \chr(0xC0 | ($cp >> 6)) . \chr(0x80 | ($cp & 0x3F));
        }
        if ($cp <= 0xFFFF) {
            return \chr(0xE0 | ($cp >> 12)) . \chr(0x80 | (($cp >> 6) & 0x3F)) . \chr(0x80 | ($cp & 0x3F));
        }
        return \chr(0xF0 | ($cp >> 18))
            . \chr(0x80 | (($cp >> 12) & 0x3F))
            . \chr(0x80 | (($cp >> 6) & 0x3F))
            . \chr(0x80 | ($cp & 0x3F));
    }

    private static function parseBoolDefault(string $raw): bool
    {
        $norm = strtolower(trim($raw));
        if ($norm === 'true') {
            return true;
        }
        if ($norm === 'false') {
            return false;
        }
        throw new \RuntimeException("omnibuf: invalid bool default value '{$raw}'");
    }

    private static function parseSignedIntDefault(string $raw): int
    {
        $trimmed = trim($raw);
        if (preg_match('/^-?\d+$/', $trimmed) !== 1) {
            throw new \RuntimeException("omnibuf: invalid integer default value '{$raw}'");
        }
        return (int) $trimmed;
    }

    private static function parseUnsigned32Default(string $raw): int
    {
        $trimmed = trim($raw);
        if (preg_match('/^\d+$/', $trimmed) !== 1) {
            throw new \RuntimeException("omnibuf: invalid uint32 default value '{$raw}'");
        }
        return (int) $trimmed;
    }

    private static function parseFloatDefault(string $raw, bool $isFloat32): float
    {
        $trimmed = trim($raw);
        $lower = strtolower($trimmed);
        if ($lower === 'inf' || $lower === '+inf' || $lower === 'infinity' || $lower === '+infinity') {
            return \INF;
        }
        if ($lower === '-inf' || $lower === '-infinity') {
            return -\INF;
        }
        if ($lower === 'nan' || $lower === '+nan' || $lower === '-nan') {
            return \NAN;
        }
        if (!is_numeric($trimmed)) {
            throw new \RuntimeException("omnibuf: invalid float default value '{$raw}'");
        }
        $val = (float) $trimmed;
        if ($val === 0.0 && str_starts_with($trimmed, '-')) {
            $val = -0.0;
        }
        if ($isFloat32) {
            /** @var array{1: float} $u */
            $u = unpack('g', pack('g', $val));
            return $u[1];
        }
        return $val;
    }

    /**
     * @param array<string, array{isClosed: bool, firstValue: int, valuesByName: array<string, int>}> $enumIndex
     */
    private static function resolveEnumDefault(
        FieldDescriptorProto $field,
        bool $hasDefault,
        string $raw,
        array $enumIndex,
    ): int {
        $enumKey = self::normalizeTypeName((string) $field->getTypeName());
        if ($hasDefault) {
            $trimmed = trim($raw);
            if (isset($enumIndex[$enumKey]['valuesByName'][$trimmed])) {
                return $enumIndex[$enumKey]['valuesByName'][$trimmed];
            }
            if (preg_match('/^-?\d+$/', $trimmed) === 1) {
                return (((int) $trimmed) << 32) >> 32;
            }
            throw new \RuntimeException(
                "omnibuf: unknown enum default '{$raw}' for '{$enumKey}'",
            );
        }
        if (isset($enumIndex[$enumKey]) && $enumIndex[$enumKey]['isClosed']) {
            return $enumIndex[$enumKey]['firstValue'];
        }
        return 0;
    }

    private static function validateExtension(FieldDescriptorProto $ext, string $context): void
    {
        $extendee = self::normalizeTypeName((string) $ext->getExtendee());
        if (!isset(self::OPTION_EXTENDEES[$extendee])) {
            $name = (string) $ext->getName();
            throw new \RuntimeException(
                "omnibuf: non-option extension '{$name}' extending '{$extendee}' in '{$context}' is not supported in Editions",
            );
        }
    }
}
