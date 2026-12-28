package routing

import (
	"fmt"
	"net/netip"
	"regexp"
	"strings"
)

const (
	maxGeoBytes       = 16 << 20
	maxGeoDepth       = 8
	maxGeoGroups      = 4096
	maxGeoEntries     = 1_000_000
	maxGeoGroupCodeLn = 128
)

// GeositeGroup is one named v2ray geosite category converted to sing-box
// domain predicates.
type GeositeGroup struct {
	Code  string
	Rules DomainRules
}

// GeositeDB is a decoded custom geosite.dat.
type GeositeDB struct {
	Groups map[string]GeositeGroup
}

// GeoIPGroup is one named v2ray geoip category converted to canonical CIDRs.
type GeoIPGroup struct {
	Code  string
	CIDRs []string
}

// GeoIPDB is a decoded custom geoip.dat.
type GeoIPDB struct {
	Groups map[string]GeoIPGroup
}

func newGeositeDB() *GeositeDB { return &GeositeDB{Groups: map[string]GeositeGroup{}} }
func newGeoIPDB() *GeoIPDB     { return &GeoIPDB{Groups: map[string]GeoIPGroup{}} }

// DecodeGeosite decodes the standard v2ray geosite.dat protobuf wire format
// with a bounded standard-library decoder (no generated code). Unknown fields
// are skipped; malformed lengths, invalid wire types, excessive nesting,
// oversized input or invalid entries fail closed.
func DecodeGeosite(data []byte) (*GeositeDB, error) {
	if len(data) == 0 {
		return nil, fmt.Errorf("routing: empty geosite database")
	}
	if len(data) > maxGeoBytes {
		return nil, fmt.Errorf("routing: geosite database exceeds %d bytes", maxGeoBytes)
	}
	db := newGeositeDB()
	entries := 0
	groupCount := 0
	err := walkMessage(data, 0, func(field int, wire int, _ uint64, payload []byte) error {
		if field != 1 || wire != 2 {
			return nil
		}
		groupCount++
		if groupCount > maxGeoGroups {
			return fmt.Errorf("geosite database has too many groups")
		}
		var code string
		var rules DomainRules
		err := walkMessage(payload, 1, func(f int, w int, v uint64, p []byte) error {
			switch {
			case f == 1 && w == 2:
				if len(p) == 0 || len(p) > maxGeoGroupCodeLn {
					return fmt.Errorf("invalid geosite group code length %d", len(p))
				}
				code = strings.ToLower(strings.TrimSpace(string(p)))
			case f == 2 && w == 2:
				entries++
				if entries > maxGeoEntries {
					return fmt.Errorf("geosite database has too many entries")
				}
				typ := uint64(0)
				var value string
				seenValue := false
				if err := walkMessage(p, 2, func(df int, dw int, dv uint64, dp []byte) error {
					switch {
					case df == 1 && dw == 0:
						if dv > 3 {
							return fmt.Errorf("unsupported geosite domain type %d", dv)
						}
						typ = dv
					case df == 2 && dw == 2:
						if len(dp) == 0 || len(dp) > maxEntryLength {
							return fmt.Errorf("invalid geosite domain value length")
						}
						if hasControl(string(dp)) {
							return fmt.Errorf("geosite domain contains control characters")
						}
						value = string(dp)
						seenValue = true
					}
					return nil
				}); err != nil {
					return err
				}
				if !seenValue {
					return fmt.Errorf("geosite domain entry has no value")
				}
				if err := appendGeositeDomain(&rules, typ, value); err != nil {
					return err
				}
			}
			return nil
		})
		if err != nil {
			return err
		}
		if code == "" {
			return fmt.Errorf("geosite group has no code")
		}
		if !validGeoCode(code) {
			return fmt.Errorf("invalid geosite group code %q", code)
		}
		existing := db.Groups[code]
		existing.Code = code
		mergeDomainRules(&existing.Rules, rules)
		db.Groups[code] = existing
		return nil
	})
	if err != nil {
		return nil, fmt.Errorf("routing: decode geosite.dat: %w", err)
	}
	if len(db.Groups) == 0 {
		return nil, fmt.Errorf("routing: geosite.dat contains no groups")
	}
	return db, nil
}

func appendGeositeDomain(rules *DomainRules, typ uint64, value string) error {
	switch typ {
	case 0: // Plain: substring/keyword
		kw := strings.ToLower(strings.TrimSpace(value))
		if kw == "" {
			return fmt.Errorf("empty geosite keyword")
		}
		appendUnique(&rules.DomainKeyword, kw)
	case 1: // Regexp
		re := strings.TrimSpace(value)
		if len(re) > maxEntryLength {
			return fmt.Errorf("geosite regexp too long")
		}
		if _, err := regexp.Compile(re); err != nil {
			return fmt.Errorf("invalid geosite regexp: %w", err)
		}
		appendUnique(&rules.DomainRegex, re)
	case 2, 3: // Domain suffix / Full (exact)
		d, err := normalizeDomain(value)
		if err != nil {
			return fmt.Errorf("invalid geosite domain: %w", err)
		}
		if typ == 3 {
			appendUnique(&rules.Domain, d)
		} else {
			appendUnique(&rules.DomainSuffix, d)
		}
	default:
		return fmt.Errorf("unsupported geosite type %d", typ)
	}
	return nil
}

// DecodeGeoIP decodes the standard v2ray geoip.dat protobuf wire format with
// the same bounded standard-library decoder and fails closed on invalid data.
func DecodeGeoIP(data []byte) (*GeoIPDB, error) {
	if len(data) == 0 {
		return nil, fmt.Errorf("routing: empty geoip database")
	}
	if len(data) > maxGeoBytes {
		return nil, fmt.Errorf("routing: geoip database exceeds %d bytes", maxGeoBytes)
	}
	db := newGeoIPDB()
	entries := 0
	groupCount := 0
	seen := map[string]map[string]bool{}
	err := walkMessage(data, 0, func(field int, wire int, _ uint64, payload []byte) error {
		if field != 1 || wire != 2 {
			return nil
		}
		groupCount++
		if groupCount > maxGeoGroups {
			return fmt.Errorf("geoip database has too many groups")
		}
		var code string
		var cidrs []string
		err := walkMessage(payload, 1, func(f int, w int, v uint64, p []byte) error {
			switch {
			case f == 1 && w == 2:
				if len(p) == 0 || len(p) > maxGeoGroupCodeLn {
					return fmt.Errorf("invalid geoip group code length %d", len(p))
				}
				code = strings.ToLower(strings.TrimSpace(string(p)))
			case f == 2 && w == 2:
				entries++
				if entries > maxGeoEntries {
					return fmt.Errorf("geoip database has too many entries")
				}
				var rawIP []byte
				prefixLen := uint64(0)
				haveIP := false
				if err := walkMessage(p, 2, func(cf int, cw int, cv uint64, cp []byte) error {
					switch {
					case cf == 1 && cw == 2:
						if len(cp) != 4 && len(cp) != 16 {
							return fmt.Errorf("invalid geoip address length %d", len(cp))
						}
						rawIP = cp
						haveIP = true
					case cf == 2 && cw == 0:
						prefixLen = cv
					}
					return nil
				}); err != nil {
					return err
				}
				if !haveIP {
					return fmt.Errorf("geoip CIDR has no address")
				}
				addr, ok := netip.AddrFromSlice(rawIP)
				if !ok {
					return fmt.Errorf("invalid geoip address")
				}
				addr = addr.Unmap()
				bits := 32
				if addr.Is6() {
					bits = 128
				}
				if prefixLen > uint64(bits) {
					return fmt.Errorf("invalid geoip prefix length %d", prefixLen)
				}
				cidr := netip.PrefixFrom(addr, int(prefixLen)).Masked().String()
				cidrs = append(cidrs, cidr)
			case f == 3 && w == 0:
				if v != 0 {
					return fmt.Errorf("geoip reverse-match groups are not supported")
				}
			}
			return nil
		})
		if err != nil {
			return err
		}
		if code == "" {
			return fmt.Errorf("geoip group has no code")
		}
		if !validGeoCode(code) {
			return fmt.Errorf("invalid geoip group code %q", code)
		}
		existing := db.Groups[code]
		existing.Code = code
		if seen[code] == nil {
			seen[code] = map[string]bool{}
		}
		for _, cidr := range cidrs {
			if !seen[code][cidr] {
				seen[code][cidr] = true
				existing.CIDRs = append(existing.CIDRs, cidr)
			}
		}
		db.Groups[code] = existing
		return nil
	})
	if err != nil {
		return nil, fmt.Errorf("routing: decode geoip.dat: %w", err)
	}
	if len(db.Groups) == 0 {
		return nil, fmt.Errorf("routing: geoip.dat contains no groups")
	}
	return db, nil
}

// walkMessage scans one protobuf wire message. It supports wire types 0
// (varint), 1 (64-bit), 2 (length-delimited) and 5 (32-bit); groups and
// invalid field numbers are rejected. Only bounded lengths and depths are
// accepted.
func walkMessage(data []byte, depth int, fn func(field int, wire int, value uint64, payload []byte) error) error {
	if depth > maxGeoDepth {
		return fmt.Errorf("protobuf nesting exceeds %d", maxGeoDepth)
	}
	if len(data) > maxGeoBytes {
		return fmt.Errorf("protobuf message exceeds %d bytes", maxGeoBytes)
	}
	pos := 0
	for pos < len(data) {
		key, err := readVarint(data, &pos)
		if err != nil {
			return err
		}
		field := key >> 3
		wire := int(key & 7)
		if field == 0 || field > (1<<29)-1 {
			return fmt.Errorf("invalid protobuf field number %d", field)
		}
		switch wire {
		case 0:
			value, err := readVarint(data, &pos)
			if err != nil {
				return err
			}
			if err := fn(int(field), wire, value, nil); err != nil {
				return err
			}
		case 1:
			if len(data)-pos < 8 {
				return fmt.Errorf("truncated fixed64 field")
			}
			pos += 8
			if err := fn(int(field), wire, 0, nil); err != nil {
				return err
			}
		case 2:
			length, err := readVarint(data, &pos)
			if err != nil {
				return err
			}
			if length > uint64(len(data)-pos) {
				return fmt.Errorf("truncated length-delimited field")
			}
			end := pos + int(length)
			payload := data[pos:end]
			pos = end
			if err := fn(int(field), wire, 0, payload); err != nil {
				return err
			}
		case 5:
			if len(data)-pos < 4 {
				return fmt.Errorf("truncated fixed32 field")
			}
			pos += 4
			if err := fn(int(field), wire, 0, nil); err != nil {
				return err
			}
		default:
			return fmt.Errorf("unsupported protobuf wire type %d", wire)
		}
	}
	return nil
}

func readVarint(data []byte, pos *int) (uint64, error) {
	var value uint64
	for i := 0; i < 10; i++ {
		if *pos >= len(data) {
			return 0, fmt.Errorf("truncated protobuf varint")
		}
		b := data[*pos]
		*pos++
		if i == 9 && b > 1 {
			return 0, fmt.Errorf("protobuf varint overflow")
		}
		value |= uint64(b&0x7f) << (7 * i)
		if b < 0x80 {
			return value, nil
		}
	}
	return 0, fmt.Errorf("protobuf varint too long")
}

func appendUnique(list *[]string, value string) {
	for _, existing := range *list {
		if existing == value {
			return
		}
	}
	*list = append(*list, value)
}

func mergeDomainRules(dst *DomainRules, src DomainRules) {
	for _, v := range src.Domain {
		appendUnique(&dst.Domain, v)
	}
	for _, v := range src.DomainSuffix {
		appendUnique(&dst.DomainSuffix, v)
	}
	for _, v := range src.DomainKeyword {
		appendUnique(&dst.DomainKeyword, v)
	}
	for _, v := range src.DomainRegex {
		appendUnique(&dst.DomainRegex, v)
	}
}
