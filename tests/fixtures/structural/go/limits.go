package limits

// Valid Go that tree-sitter-go 0.25.0 cannot parse, each a named grammar limit:
// a method's own type parameters (Go 1.27) and `new` of an expression (Go 1.26).
type Store struct{}

func (s *Store) Query[T any](key string) T {
	var zero T
	return zero
}

func Title() *string {
	return new("title")
}

func After() int { return Count() }
