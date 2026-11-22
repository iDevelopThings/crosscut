package demo

type Vec struct {
	X float64
}

func (v Vec) Length() float64 { return v.X }

func ByValue(v Vec) float64 {
	return v.Length() + v.X
}

func ByPointer(v *Vec) {
	v.X = 2
}
