package main

import (
	_ "embed"
	"fmt"

	"example.com/fixture/shapes"
)

//go:embed greeting.txt
var greeting string

func main() {
	fmt.Println(greeting, shapes.Scale(shapes.Unit(), 2))
}
