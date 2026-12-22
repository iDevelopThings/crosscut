#include "macros.h"

TEST_CASE("Actors tick once a frame", "[Actor]")
{
    AActor actor;
    actor.Tick(0.1f);
    SECTION("twice") { actor.Tick(0.2f); }
}

TEST(ActorTest, Spawns)
{
    Spawn();
    (this->*closed)();
    if consteval { Spawn(); }
}

int main(int argc, char** argv) { return 0; }
