//go:build linux && cgo && (amd64 || arm64)

package syntra

import "encoding/binary"

const mediaHostRouteCount = 7

// MaxMediaHostGrants bounds the immutable grant table on one provider gateway.
const MaxMediaHostGrants = 1024

// MediaHostConfig provisions the Returning media service at listener bind.
// Use a dedicated private directory on a local filesystem. Do not share or
// modify its files while the listener owns them. Change grants by joining
// Shutdown and reopening with the same authority and updated grants.
type MediaHostConfig struct {
	// Directory is an existing absolute UTF-8 path (at most 4096 bytes),
	// inaccessible to other users (e.g. mode 0700). Rust owns the SQLite file.
	Directory string
	// Grants are exact and immutable for the listener's lifetime. No grant
	// means denial. Duplicate principal/object/version entries are invalid.
	Grants []MediaGrant
}

// MediaGrant authorizes one object version for the exact nonanonymous UTF-8
// principal returned by GatewayProvider.Authorize on a proved Returning channel.
// Object and Version are application names, not credentials. There are no wildcards.
type MediaGrant struct {
	Principal string
	Object    [16]byte
	Version   uint64
	// Read permits Describe and Read, including EOF.
	Read bool
	// Upload permits Query, Begin, Put, Finalize and Abort. Rust also checks
	// that the authenticated principal is the transfer owner.
	Upload bool
}

// encodeGrants produces the bounded counted records consumed only at native bind.
func (cfg MediaHostConfig) encodeGrants() ([]byte, error) {
	if len(cfg.Directory) == 0 || len(cfg.Directory) > 4096 || len(cfg.Grants) == 0 || len(cfg.Grants) > MaxMediaHostGrants {
		return nil, ErrInvalid
	}
	var data []byte
	for _, g := range cfg.Grants {
		if len(g.Principal) == 0 || len(g.Principal) > 256 || g.Version == 0 {
			return nil, ErrInvalid
		}
		var access byte
		if g.Read {
			access |= 1
		}
		if g.Upload {
			access |= 2
		}
		if access == 0 {
			return nil, ErrInvalid
		}
		data = binary.BigEndian.AppendUint16(data, uint16(len(g.Principal)))
		data = append(data, g.Principal...)
		data = append(data, g.Object[:]...)
		data = binary.BigEndian.AppendUint64(data, g.Version)
		data = append(data, access)
	}
	return data, nil
}
